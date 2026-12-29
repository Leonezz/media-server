use super::{
    intra::{FIELD, decoder},
    predictive::{THIRD, prefix},
    rectangular_vol, split_at, syntax,
};
use codec_mpeg_video::{
    VideoError,
    visual::decode::{
        ComponentPlane::{Cb, Cr, Luma},
        DecodedFrame, Direction,
    },
};
use yams_diagnostics::Diagnostic;

// FFmpeg 32x16 8 Hz -c:v mpeg4 -q:v 3 -bf 0 -flags +mv4. A bar
// wraps at the left edge. SECOND has inter residuals, THIRD uses
// only motion, so a stale reference changes both macroblocks.
pub(super) const FIRST: &[u8] = b"\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e";
const SECOND: &[u8] = b"\0\0\x01\xb6\x53\xc0\xcb\x86\xaa\x1e\x0f\x01\x01\xf8\x3c\
        \x07\xf6\x20\xf0\x70\x1d\x83\x7c\x1e\x22\x01\x30\x78\
        \xbf\xfa\xc1\xf0\x20\x0f\x07\x80\x80\xfc\x1e\x03\xfb\
        \x10\x78\x38\x0e\xc1\xbe\x0f\x11\x00\x98\x3c\x5f\xfd\
        \x60\xf8\x10\x07\xbf";

fn check_bar(frame: &DecodedFrame, position: usize) {
    let width = usize::from(frame.dimensions().0);
    for row in frame.visible_rows(Luma) {
        assert_eq!(row.len(), width);
        for (x, &y) in row.iter().enumerate() {
            let expected = match x + position {
                0..=7 | 33.. => 128,
                _ if position == 0 => 32,
                30 => 31,
                31 => 33,
                32 => 126,
                _ => 32,
            };
            assert_eq!(y, expected, "x={x}, displacement={position}");
        }
    }
    for plane in [Cb, Cr] {
        assert!(frame.visible_rows(plane).flatten().all(|&v| v == 128));
    }
}

#[test]
fn predictive_frames_advance_only_after_complete_samples() {
    for width in [29, 32] {
        // At width 29 the final motion reads coded padding at x=30.
        let vol = rectangular_vol(8, width, 16, false, false);
        for split in 1..SECOND.len() {
            let mut d = decoder(&vol);
            let initial = d.decode(FIRST, || false).unwrap();
            let next = d.decode(split_at(SECOND, split), || false).unwrap();
            let third = d.decode(THIRD, || false).unwrap();
            check_bar(&initial, 0);
            check_bar(&next, 2);
            check_bar(&third, 4);
        }
    }
}

pub(super) fn copy_previous() -> Vec<u8> {
    let mut bits = prefix(1, false);
    bits.push((2, 3)); // two not_coded macroblocks
    syntax(0xb6, &bits)
}

#[test]
fn a_failed_or_cancelled_p_vop_cannot_replace_the_reference() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    let copy = copy_previous();
    for p in [SECOND, copy.as_slice()] {
        let error = d.decode(p, || false).unwrap_err();
        assert!(matches!(
            error,
            VideoError::MissingReference {
                direction: Direction::Forward
            }
        ));
        assert_eq!(
            error.diagnostic().unwrap().code(),
            "mpeg_video.missing_reference"
        );
    }
    d.decode(FIRST, || false).unwrap();
    for len in 0..SECOND.len() {
        assert!(d.decode(&SECOND[..len], || false).is_err());
    }
    for stop in 1..=4 {
        let mut calls = 0;
        assert!(matches!(
            d.decode(SECOND, || {
                calls += 1;
                calls == stop
            }),
            Err(VideoError::Cancelled)
        ));
    }
    let trailing = [SECOND, super::END].concat();
    assert!(d.decode(trailing.as_slice(), || false).is_err());
    check_bar(&d.decode(copy.as_slice(), || false).unwrap(), 0);
    check_bar(&d.decode(SECOND, || false).unwrap(), 2);
    assert!(d.decode(&FIRST[..FIRST.len() - 1], || false).is_err());
    check_bar(&d.decode(copy.as_slice(), || false).unwrap(), 2);
    check_bar(&d.decode(FIRST, || false).unwrap(), 0);
}

#[test]
fn invalid_motion_differential_does_not_wrap_into_a_valid_reference() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    d.decode(FIRST, || false).unwrap();
    let mut bits = prefix(1, false);
    // The positive endpoint +32 is a VLC word but outside [-32,31].
    bits.extend([(4, 0b0111), (13, 4), (1, 1), (1, 1)]);
    let bad = syntax(0xb6, &bits);
    let err = d.decode(bad.as_slice(), || false).unwrap_err();
    assert!(matches!(err, VideoError::Macroblock(_)));
    assert_eq!(err.diagnostic().unwrap().code(), "mpeg_video.motion_range");
    check_bar(&d.decode(copy_previous().as_slice(), || false).unwrap(), 0);
}

#[test]
fn field_vectors_wrap_before_clipping_in_frame_order() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, true, false));
    let reference = d.decode(FIELD, || false).unwrap();
    let mut bits = prefix(1, true);
    bits.extend([
        (4, 0b0111), // inter, no texture
        (1, 1),
        (2, 0b10), // field prediction, bottom then top
        (1, 1),
        (11, 0b00000011000), // dy +16 wraps to -16
        (1, 1),
        (3, 0b010), // dy +1
        (1, 1),     // skip the other macroblock
    ]);
    let p = syntax(0xb6, &bits);
    let result = d.decode(p.as_slice(), || false).unwrap();
    let rows: Vec<_> = reference.visible_rows(Luma).collect();
    for (y, output) in result.visible_rows(Luma).enumerate() {
        assert_eq!(&output[16..], &rows[y][16..]);
        if y % 2 == 0 {
            // Every bottom-field tap is above the top frame line.
            assert_eq!(&output[..16], &rows[0][..16]);
        } else {
            // The last top-field tap clips to the opposite field.
            let next = (y + 1).min(15);
            for (x, &sample) in output[..16].iter().enumerate() {
                let sum = u16::from(rows[y - 1][x]) + u16::from(rows[next][x]);
                assert_eq!(sample, sum.div_ceil(2) as u8, "x={x}, y={y}");
            }
        }
    }
}

#[test]
fn quarter_sample_uses_the_whole_motion_block_and_clips_between_passes() {
    // FFmpeg -flags +qpel+mv4, 32x16. P-VOP words are hand packed.
    // FFmpeg and Xvid agree on every output sample of these pairs.
    const VOL: &[u8] = b"\0\0\x01\x20\x08\xd4\x8d\x88\x00\x45\x01\x04\x02\x14\x38\x3f";
    for (raw, edge) in [
        (
            &b"\0\0\x01\xb6\x55\xb9\x4b\xad"[..],
            [130, 125, 134, 104, 26, 35, 31],
        ), // +1/4
        (
            &b"\0\0\x01\xb6\x55\xf9\x4b\xad"[..],
            [129, 125, 134, 104, 26, 35, 30],
        ), // round down
        (
            &b"\0\0\x01\xb6\x55\xb9\x4b\x96"[..],
            [131, 122, 140, 80, 20, 38, 29],
        ), // +1/2
        (
            &b"\0\0\x01\xb6\x55\xb9\x4b\x8b\x7f"[..],
            [130, 125, 134, 56, 26, 35, 31],
        ), // +3/4
        // Four equal +1/4 vectors. Each 8x8 block mirrors separately.
        (
            &b"\0\0\x01\xb6\x55\xb9\x49\x6b\xfd"[..],
            [130, 125, 133, 107, 32, 32, 32],
        ),
    ] {
        let mut d = decoder(VOL);
        d.decode(FIRST, || false).unwrap();
        let frame = d.decode(split_at(raw, 6), || false).unwrap();
        for row in frame.visible_rows(Luma) {
            assert_eq!(row[..4], [128; 4]);
            assert_eq!(row[4..11], edge);
            assert_eq!(row[11..], [32; 21]);
        }
    }
    // Two-dimensional step. Offset (+1/4, -1/4), ties down. Vertical
    // interpolation must see the clipped horizontal quarter samples.
    let mut d = decoder(VOL);
    d.decode(
        &b"\0\0\x01\xb6\x11\x81\xc6\x0f\x00\x23\xe0\x57\xc0\xdc\x7c\x6d\xb7\xef"[..],
        || false,
    )
    .unwrap();
    let frame = d
        .decode(&b"\0\0\x01\xb6\x55\xf9\x4b\xa7\x7f"[..], || false)
        .unwrap();
    let mut rows = frame.visible_rows(Luma).skip(7);
    assert_eq!(
        rows.next().unwrap()[3..13],
        [247, 249, 242, 251, 188, 4, 12, 6, 8, 8]
    );
    assert_eq!(
        rows.next().unwrap()[3..13],
        [120, 119, 120, 115, 128, 157, 152, 154, 154, 154]
    );
}

#[test]
fn whole_sample_quarter_vectors_can_move_in_both_directions() {
    let vol = b"\0\0\x01\x20\x08\xd4\x8d\x88\x00\x45\x01\x04\x02\x14\x38\x3f";
    for (code, edge) in [(0b0000110, 7), (0b0000111, 9)] {
        let mut d = decoder(vol);
        d.decode(FIRST, || false).unwrap();
        let mut bits = prefix(1, false);
        bits.extend([(4, 0b0111), (7, code), (1, 1), (1, 1)]);
        let raw = syntax(0xb6, &bits);
        let frame = d.decode(&raw[..], || false).unwrap();
        for row in frame.visible_rows(Luma) {
            assert!(row[..edge].iter().all(|&y| y == 128));
            assert!(row[edge..].iter().all(|&y| y == 32));
        }
    }
}

const FIELD_VOL: &[u8] = b"\0\0\x01\x20\x08\xd4\x8d\x88\x00\x45\x01\x04\x02\x1c\x38\x3f";

#[test]
fn field_quarter_sample_has_no_mirror_at_column_eight() {
    // Same step edge as FIRST, interlaced with a +1/4 offset on both
    // fields. ISO/IEC 14496-2 §7.6.2.2 uses one 16x8 support per field.
    // FFmpeg 09108af8 and a direct eight-tap sum agree at the edge.
    let mut d = decoder(FIELD_VOL);
    d.decode(
        &b"\0\0\x01\xb6\x11\x80\x71\x98\x27\xdb\xf8\xcd\xb7\xef"[..],
        || false,
    )
    .unwrap();
    let frame = d
        .decode(&b"\0\0\x01\xb6\x55\xbc\x52\xf5\x56"[..], || false)
        .unwrap();
    for row in frame.visible_rows(Luma) {
        assert_eq!(row[4..11], [130, 125, 134, 104, 26, 35, 31]);
    }
}

// FFmpeg 32x16: a luma step at y=8 and two opposite chroma ramps.
pub(super) const FIELD_STEP: &[u8] = b"\x00\x00\x01\xb6\x11\x80\x6c\x60\x4e\xb0\x32\xcc\
        \x31\x07\x81\xff\x14\x18\x56\x78\x3c\x0c\x09\xe0\
        \xc4\x81\x53\x19\xb6\xf0\x78\x1f\xf1\x41\x85\x78\
        \x3c\x0c\x09\xe0\xc4\x81\x53";

#[test]
fn field_quarter_vectors_use_vertical_field_units_for_all_three_planes() {
    // Top predicts from bottom with a negative displacement, bottom
    // from top with a positive displacement. The right MB is skipped.
    for (raw, y, cb, cr) in [
        (
            &b"\0\0\x01\xb6\x55\xbc\x52\xfa\x0f\x06\xbf"[..], // -7, +7
            [
                30, 35, 30, 21, 28, 143, 35, 190, 21, 176, 68, 183, 190, 180, 176, 180,
            ],
            [110, 121, 119, 140, 141, 160, 159, 176],
            [181, 168, 167, 141, 142, 116, 116, 96],
        ),
        (
            &b"\0\0\x01\xb6\x55\xbc\x52\xfa\xea"[..], // -1, +1
            [
                30, 28, 28, 35, 35, 21, 21, 68, 143, 190, 190, 176, 176, 183, 183, 180,
            ],
            [115, 110, 130, 131, 150, 149, 170, 171],
            [174, 181, 155, 154, 129, 128, 103, 103],
        ),
    ] {
        let mut d = decoder(FIELD_VOL);
        let source = d.decode(FIELD_STEP, || false).unwrap();
        let result = d.decode(raw, || false).unwrap();
        for (plane, expected) in [(Luma, &y[..]), (Cb, &cb[..]), (Cr, &cr[..])] {
            let rows = result.visible_rows(plane).zip(source.visible_rows(plane));
            for ((row, original), &sample) in rows.zip(expected) {
                let (predicted, skipped) = row.split_at(row.len() / 2);
                assert!(
                    predicted.iter().all(|&v| v == sample),
                    "{plane:?} expected {sample}, got {predicted:?}"
                );
                assert_eq!(skipped, &original[predicted.len()..]);
            }
        }
    }
}
