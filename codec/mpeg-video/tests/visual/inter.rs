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
const FIRST: &[u8] = b"\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e";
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

fn copy_previous() -> Vec<u8> {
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
