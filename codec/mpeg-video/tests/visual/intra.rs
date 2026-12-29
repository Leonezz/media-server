use super::{pictures::FLAT, *};
use codec_mpeg_video::{
    VideoError,
    visual::{
        decode::{
            ComponentPlane::{Cb, Cr, Luma},
            DecodedFrame, Decoder,
        },
        picture::{Combined, Picture},
    },
};

// Independent elementary streams, FFmpeg mpeg4 at 8 Hz, -g 1 -q:v 4
// -threads 1. Cb 90, Cr 175. The first has -ps 3 and a packet per MB.
const PACKETS: &[u8] = b"\0\0\x01\xb6\x11\x82\x46\x0a\x76\x34\x60\xb2\x0d\xef\0\
        \0\xc8\x8c\x46\xc6\x8c\x16\x41\xbd";
// Y = 40 + (y % 8) * 18, -flags +aic.
const AC_LEFT: &[u8] = b"\0\0\x01\xb6\x11\x82\x6a\x26\x06\x12\x47\x22\x96\xc1\xe0\
        \xff\xaf\x07\x8f\xff\xe4\x13\x58\x2c\x83\x7e\x6d\xb7\xef";
// Y = 36 + (x % 8) * 20, -flags +aic.
const AC_TOP: &[u8] = b"\0\0\x01\xb6\x11\x82\x58\xa4\x18\x20\x83\x21\x13\xb0\x60\
        \x82\x0c\x84\x4e\xc1\x82\x08\x32\x11\x3b\x06\x08\x20\xc8\x44\
        \xe0\xb2\x0d\xfb\xb6\x0f\x07\xfd\x38\x3c\x7f\xff\x20\x9a\xd8\
        \x3c\x1f\xf4\xe0\xf1\xff\xfc\x82\x6f\xbf";
// Y = 40 + (x % 8) * 10 + (y % 2) * 70, -flags +ilme+ildct+aic -alternate_scan 1.
pub(super) const FIELD: &[u8] = b"\0\0\x01\xb6\x11\x84\x9c\x42\x50\x3c\x1f\xfa\xa0\xc0\x9a\
        \xc1\xe0\xff\xd5\x06\x04\xd0\x63\x30\x78\x3f\xf5\x41\x81\x34\
        \x16\x41\xbe\xec\x1e\x0f\xfd\x50\x60\x4d\x60\xf0\x7f\xea\x83\
        \x02\x6b\x07\x83\xff\x54\x18\x13\x58\x3c\x1f\xfa\xa0\xc0\x9b\
        \xef";

pub(super) fn decoder(vol: &[u8]) -> Decoder {
    let (cfg, _) = check(vol, Context::default());
    Decoder::try_from(layer(&cfg, 0)).unwrap()
}

fn verify(frame: &DecodedFrame, expected: impl Fn(usize, usize) -> u8) {
    let (w, h) = frame.dimensions();
    for (plane, div) in [(Luma, 1), (Cb, 2), (Cr, 2)] {
        let rows = frame.visible_rows(plane);
        assert_eq!(rows.len(), usize::from(h.div_ceil(div)));
        for (y, row) in rows.enumerate() {
            assert_eq!(row.len(), usize::from(w.div_ceil(div)));
            for (x, &value) in row.iter().enumerate() {
                let reference = match plane {
                    Luma => expected(x, y),
                    Cb => 90,
                    Cr => 175,
                };
                assert!(
                    value.abs_diff(reference) <= 1,
                    "{plane:?} ({x}, {y}): {value} vs {reference}"
                );
            }
        }
    }
}

#[test]
fn independent_flat_quadrants_are_exact_for_every_input_split() {
    let vol = rectangular_vol(25, 16, 16, false, false);
    let (cfg, _) = check(&vol, Context::default());
    let active = layer(&cfg, 0);
    let mut d = Decoder::try_from(active).unwrap();
    let syntax = Picture::decode_with_exact(FLAT, Combined::try_from(active).unwrap()).unwrap();
    for split in 1..FLAT.len() {
        let decoded = d.decode(split_at(FLAT, split), || false).unwrap();
        assert_eq!(decoded.header(), syntax.header());
        assert_eq!(decoded.dimensions(), (16, 16));
        for (y, row) in decoded.visible_rows(Luma).enumerate() {
            let (a, b) = if y < 8 { (130, 126) } else { (0, 255) };
            assert_eq!(&row[..8], &[a; 8]);
            assert_eq!(&row[8..], &[b; 8]);
        }
        for (plane, value) in [(Cb, 128), (Cr, 64)] {
            assert!(decoded.visible_rows(plane).all(|row| row == [value; 8]));
        }
    }
}

#[test]
fn prediction_is_reset_on_the_second_packet_and_odd_edges_are_cropped() {
    for (w, h) in [(32, 16), (31, 15), (17, 9)] {
        let mut d = decoder(&rectangular_vol(8, w, h, false, true));
        let frame = d.decode(PACKETS, || false).unwrap();
        assert_eq!(frame.dimensions(), (w, h));
        verify(&frame, |x, y| 40 + 60 * (x / 16) as u8 + 20 * (y / 8) as u8);
    }
}

#[test]
fn ac_edges_propagate_along_both_axes_and_field_dct_interleaves_only_luma() {
    let decode = |w, h, field, bytes: &[u8]| {
        let vol = rectangular_vol(8, w, h, field, false);
        let (cfg, _) = check(&vol, Context::default());
        let active = layer(&cfg, 0);
        let pic = Picture::decode_with_exact(bytes, Combined::try_from(active).unwrap()).unwrap();
        let mbs = pic.packets()[0].macroblocks();
        if field {
            assert!(mbs.iter().any(|mb| mb.dct_type() == Some(true)));
            assert!(
                pic.header()
                    .coded
                    .as_ref()
                    .unwrap()
                    .interlace
                    .unwrap()
                    .alternate_vertical_scan_flag
            );
        } else {
            assert!(mbs.iter().any(|mb| mb.ac_pred_flag()));
        }
        let frame = Decoder::try_from(active)
            .unwrap()
            .decode(bytes, || false)
            .unwrap();
        assert_eq!(frame.header(), pic.header());
        frame
    };
    verify(&decode(32, 16, false, AC_LEFT), |_, y| {
        [39, 57, 76, 93, 113, 130, 149, 167][y % 8]
    });
    verify(&decode(16, 32, false, AC_TOP), |x, _| {
        [37, 56, 76, 95, 117, 136, 156, 175][x % 8]
    });
    verify(&decode(32, 16, true, FIELD), |x, y| {
        [41, 49, 61, 71, 79, 89, 101, 109][x % 8] + 70 * (y % 2) as u8
    });
}

#[test]
fn downloaded_matrix_is_reordered_from_zigzag_before_inverse_quantisation() {
    // -mpeg_quant 1, raster weights 8,13,19 and 61 copies of 28.
    let vol: &[u8] = b"\0\0\x01\x20\0\xc4\x8d\x88\0\x45\0\x84\x02\x14\xc2\
        \x03\x47\x07\x07\x04\xc7\x07\x07\x07\x07\x07\x07\x07\x07\x07\
        \x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\
        \x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\
        \x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07\
        \x07\x07\x07\x18";
    let raw: &[u8] = b"\0\0\x01\xb6\x11\x82\x58\x59\x07\x80\xfe\x44\x0a\x89\xd8\
        \x3c\x07\xf2\x20\x54\x4e\xc1\xe0\x3f\x91\x02\xa2\x76\x0f\x01\
        \xfc\x88\x15\x13\x82\xc8\x37\xbf";
    let frame = decoder(vol).decode(raw, || false).unwrap();
    verify(&frame, |x, _| [19, 40, 61, 80, 100, 119, 140, 161][x % 8]);
}

#[test]
fn cancelled_truncated_or_overlong_vops_never_supply_a_partial_picture() {
    let vol = rectangular_vol(8, 32, 16, false, true);
    let mut d = decoder(&vol);
    for stop in 1..=4 {
        let mut calls = 0;
        let r = d.decode(PACKETS, || {
            calls += 1;
            calls == stop
        });
        assert!(matches!(r, Err(VideoError::Cancelled)));
        assert_eq!(calls, stop);
    }
    let cfg = check(&vol, Context::default()).0;
    let context = Combined::try_from(layer(&cfg, 0)).unwrap();
    for end in 0..PACKETS.len() {
        let data = &PACKETS[..end];
        let expected = Picture::decode_with_exact(data, context)
            .unwrap_err()
            .diagnostic()
            .unwrap();
        let actual = d.decode(data, || false).unwrap_err().diagnostic().unwrap();
        assert_eq!(actual.code(), expected.code());
        assert_eq!(actual.fields(), expected.fields());
    }
    let suffix = [PACKETS, END].concat();
    assert!(d.decode(suffix.as_slice(), || false).is_err());
    let uncoded = syntax(0xb6, &[(2, 1), (1, 0), (1, 1), (3, 1), (1, 1), (1, 0)]);
    assert!(matches!(
        d.decode(uncoded.as_slice(), || false),
        Err(VideoError::Unsupported {
            field: "vop_coded",
            value: 0
        })
    ));
    verify(&d.decode(PACKETS, || false).unwrap(), |x, y| {
        40 + 60 * (x / 16) as u8 + 20 * (y / 8) as u8
    });
}

#[test]
fn known_syntax_does_not_bypass_the_pixel_budget_or_promise_references() {
    let huge = rectangular_vol(8, 8191, 8191, false, false);
    let cfg = check(&huge, Context::default()).0;
    assert!(Combined::try_from(layer(&cfg, 0)).is_ok());
    assert!(matches!(
        Decoder::try_from(layer(&cfg, 0)),
        Err(VideoError::Limit {
            resource: "image pixels",
            ..
        })
    ));
    let mut d = decoder(VOL);
    assert!(matches!(
        d.decode(P, || false),
        Err(VideoError::MissingReference {
            direction: codec_mpeg_video::visual::decode::Direction::Forward
        })
    ));
    assert!(matches!(
        d.decode(B, || false),
        Err(VideoError::MissingReference {
            direction: codec_mpeg_video::visual::decode::Direction::Backward
        })
    ));
}
