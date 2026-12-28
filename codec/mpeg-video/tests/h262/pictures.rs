#[path = "inter.rs"]
mod inter;

use super::*;
use codec_mpeg_video::h262::decode::{DecodedFrame, Decoder, Plane};
use std::error::Error;

const END: &[u8] = b"\0\0\x01\xb7";
const USER: &[u8] = b"\0\0\x01\xb2abc";

fn sequence(w: u16, h: u16) -> Vec<u8> {
    let mut seq = SEQUENCE.to_vec();
    seq[4..7].copy_from_slice(&[(w >> 4) as u8, ((w << 4) | (h >> 8)) as u8, h as u8]);
    seq
}

fn config(w: u16, h: u16, progressive: bool, chroma: u8) -> Bytes {
    let mut ext = EXT.to_vec();
    ext[5] = 0x80 | (u8::from(progressive) << 3) | (chroma << 1);
    Bytes::from([sequence(w, h), ext].concat())
}

fn coding(structure: u8) -> Vec<u8> {
    let mut c = IC.to_vec();
    c[6] = 0xf0 | structure;
    c[7] = 0;
    c[8] = 0;
    c
}

fn decode(decoder: &mut Decoder, parts: &[&[u8]]) -> Result<DecodedFrame, VideoError> {
    decoder.decode(Bytes::from(parts.concat()), || false)
}

fn bytes(frame: &DecodedFrame, plane: Plane) -> Vec<u8> {
    frame.visible_rows(plane).flatten().copied().collect()
}

#[test]
fn visible_rows_crop_the_padded_component_grids_and_share_the_last_output() {
    let cfg = config(13, 11, true, 1);
    let mut decoder = Decoder::from_config(cfg.clone()).unwrap();
    let frame = decode(&mut decoder, &[GROUP, USER, I, IC, USER, FIRST]).unwrap();
    assert_eq!(frame.sequence().dimensions(), (13, 11));
    assert_eq!(frame.first_picture().kind, PictureType::Intra);
    assert!(frame.second_field().is_none());
    let rows = frame.visible_rows(Plane::Luma);
    assert_eq!(rows.len(), 11);
    for (y, row) in rows.enumerate() {
        assert_eq!(row.len(), 13);
        let (left, right) = if y < 8 { (130, 126) } else { (0, 255) };
        assert_eq!(row[..8], [left; 8]);
        assert_eq!(row[8..], [right; 5]);
    }
    assert_eq!(bytes(&frame, Plane::Cb), [128; 42]);
    assert_eq!(bytes(&frame, Plane::Cr), [64; 42]);
    let clone = frame.clone();
    assert!(std::ptr::eq(
        frame.visible_rows(Plane::Luma).next().unwrap(),
        clone.visible_rows(Plane::Luma).next().unwrap()
    ));
    let next = decode(&mut decoder, &[&config(16, 16, true, 1), I, IC, FIRST, END]).unwrap();
    assert_eq!(next.sequence().dimensions(), (16, 16));
    assert!(decode(&mut decoder, &[I, IC, FIRST]).is_err());
    assert_eq!(bytes(&clone, Plane::Cr), [64; 42]);
}

#[test]
fn fields_weave_in_either_order_and_reject_incomplete_or_mixed_pairs() {
    let cfg = config(16, 30, false, 1);
    let mut decoder = Decoder::from_config(cfg).unwrap();
    let top = coding(1);
    let bottom = coding(2);
    let flat = payload(1, &format!("00001 0 1 1 {DC}"));
    for (a, b) in [(&top, &bottom), (&bottom, &top)] {
        let mut other = b.clone();
        other[7] |= 0x10; // Independent q_scale_type.
        let f = decode(&mut decoder, &[I, a, FIRST, I, &other, &flat]).unwrap();
        assert_eq!(f.first_picture().temporal_reference, 0);
        assert_eq!(f.second_field().unwrap().temporal_reference, 0);
        assert!(!f.first_picture().coding.q_scale_type);
        assert!(f.second_field().unwrap().coding.q_scale_type);
        for (i, row) in f.visible_rows(Plane::Luma).enumerate() {
            if (i % 2 == 0) == (a == &top) {
                assert_eq!(row[0], if i < 16 { 130 } else { 0 });
                assert_eq!(row[15], if i < 16 { 126 } else { 255 });
            } else {
                assert_eq!(row, [128; 16]);
            }
        }
        assert_eq!(f.visible_rows(Plane::Cr).len(), 15);
        for (i, row) in f.visible_rows(Plane::Cr).enumerate() {
            assert_eq!(row, [if (i % 2 == 0) == (a == &top) { 64 } else { 128 }; 8]);
        }
    }
    for tail in [
        vec![],
        [I, &top, FIRST].concat(),
        [I, &coding(3), FIRST].concat(),
        [GROUP, I, &bottom, FIRST].concat(),
        [&config(16, 32, false, 1), I, &bottom, FIRST].concat(),
    ] {
        assert!(decode(&mut decoder, &[I, &top, FIRST, &tail]).is_err());
    }
}

#[test]
fn field_dct_interleaves_luma_and_full_height_chroma_in_transmission_order() {
    // All four Y blocks increment by one. Each chroma pair increments
    // Cb by one and decrements Cr by one, with the left pair first.
    for (chroma, pairs) in [(1, 1), (2, 2), (3, 4)] {
        let mut decoder = Decoder::from_config(config(16, 32, false, chroma)).unwrap();
        let y = "00 1 10 ".repeat(4);
        let uv = "01 1 10 01 0 10 ".repeat(pairs);
        let field = payload(1, &format!("00001 0 1 1 1 {y}{uv}"));
        let frame = payload(2, &format!("00001 0 1 1 0 {y}{uv}"));
        let f = decode(&mut decoder, &[I, &coding(3), &field, &frame]).unwrap();
        for (line, r) in f.visible_rows(Plane::Luma).enumerate() {
            let bottom = if line < 16 { line % 2 } else { (line - 16) / 8 };
            assert_eq!(r[..8], [129 + 2 * bottom as u8; 8]);
            assert_eq!(r[8..], [130 + 2 * bottom as u8; 8]);
        }
        for (plane, dir) in [(Plane::Cb, 1), (Plane::Cr, -1)] {
            for (line, row) in f.visible_rows(plane).enumerate() {
                let bottom = if pairs == 1 {
                    0
                } else if line < 16 {
                    line % 2
                } else {
                    (line - 16) / 8
                };
                for (x, &v) in row.iter().enumerate() {
                    let i = 1 + bottom + 2 * (x / 8);
                    assert_eq!(v, (128 + dir * i as i16) as u8);
                }
            }
        }
    }
}

#[test]
fn slice_starts_must_tile_the_coded_grid_in_order() {
    let mut decoder = Decoder::from_config(config(32, 16, true, 1)).unwrap();
    let second = payload(1, &format!("00001 0 011 1 {DC}"));
    let f = decode(&mut decoder, &[I, IC, FIRST, &second]).unwrap();
    assert_eq!(f.visible_rows(Plane::Luma).next().unwrap()[16..], [128; 16]);
    for (a, b, expected, actual) in [(FIRST, FIRST, 1, 0), (&second[..], FIRST, 0, 1)] {
        let e = decode(&mut decoder, &[I, IC, a, b]).unwrap_err();
        assert!(matches!(e,VideoError::Coverage{expected:e,actual:a} if (e,a)==(expected,actual)));
        assert_eq!(e.diagnostic().unwrap().code(), "mpeg_video.coverage");
    }
    assert!(matches!(
        decode(&mut decoder, &[I, IC, FIRST]),
        Err(VideoError::Missing { .. })
    ));
    let err = decode(&mut decoder, &[I, IC, FIRST, &second[..5]]).unwrap_err();
    assert!(matches!(err, VideoError::Unit(_)));
    assert!(err.source().is_some());
    let f = decode(&mut decoder, &[I, IC, FIRST, &second]).unwrap();
    assert_eq!(f.sequence().dimensions(), (32, 16));
}

#[test]
fn matrix_changes_commit_only_with_a_complete_frame_and_reset_at_the_next_sequence() {
    let cfg = config(16, 16, true, 1);
    let mut decoder = Decoder::from_config(cfg.clone()).unwrap();
    let ac = payload(1, "00100 0 1 1 100 110 10 100 10 100 10 100 10 00 10 00 10");
    let mut matrix = vec![(4, 3), (1, 1), (8, 8)];
    matrix.extend([(8, 112); 63]);
    matrix.extend([(1, 0), (1, 0), (1, 0)]);
    let update = bits(0xb5, &matrix);
    let plane = |f: DecodedFrame| bytes(&f, Plane::Luma);
    let baseline = plane(decode(&mut decoder, &[I, IC, &ac]).unwrap());
    assert!(decode(&mut decoder, &[I, IC, &update, &ac, &ac, END]).is_err());
    assert_eq!(
        baseline,
        plane(decode(&mut decoder, &[I, IC, &ac]).unwrap())
    );
    let changed = plane(decode(&mut decoder, &[I, IC, USER, &update, USER, &ac]).unwrap());
    // A seek to the next I picture must restore the preceding update
    // even when no sequence header is repeated at the seek point.
    use codec_mpeg_video::h262::access::{AccessUnit, Configuration};
    let base = Configuration::from_headers(&Headers::decode_exact(cfg.clone()).unwrap()).unwrap();
    let raw = [I, IC, USER, &update, USER, &ac].concat();
    let parsed = Headers::decode_exact(&raw[..]).unwrap();
    let plan = AccessUnit::plan(&parsed, Some(&base)).unwrap();
    let mut seek = Decoder::from_configuration(plan.next_configuration().unwrap().clone());
    assert_eq!(changed, plane(decode(&mut seek, &[I, IC, &ac]).unwrap()));
    assert_ne!(changed, baseline);
    assert_eq!(changed, plane(decode(&mut decoder, &[I, IC, &ac]).unwrap()));
    assert_eq!(
        baseline,
        plane(decode(&mut decoder, &[&cfg, I, IC, &ac]).unwrap())
    );
}

#[test]
fn cancellation_including_the_commit_boundary_never_activates_a_partial_replacement() {
    let mut decoder = Decoder::from_config(config(16, 16, true, 1)).unwrap();
    let new = config(16, 32, true, 1);
    let mut row = FIRST.to_vec();
    row[3] = 2;
    let raw = Bytes::from([&new[..], I, IC, FIRST, &row, END].concat());
    let mut calls = 0;
    Decoder::default()
        .decode(raw.clone(), || {
            calls += 1;
            false
        })
        .unwrap();
    assert!(calls >= 4);
    for stop in 1..=calls {
        let mut check = 0;
        let err = decoder
            .decode(raw.clone(), || {
                check += 1;
                check == stop
            })
            .unwrap_err();
        assert!(matches!(err, VideoError::Cancelled));
        assert_eq!(err.diagnostic().unwrap().code(), "mpeg_video.cancelled");
        let f = decode(&mut decoder, &[I, IC, FIRST]).unwrap();
        assert_eq!(f.sequence().dimensions(), (16, 16));
    }
}

#[test]
fn framing_requires_adjacent_extensions_and_rejects_unsupported_picture_tools() {
    let cfg = config(16, 16, true, 1);
    let reserved = bits(0xb5, &[(4, 6), (4, 13)]);
    let scalable = bits(0xb5, &[(4, 5), (4, 13)]);
    let q = bits(0xb5, &[(4, 3), (4, 0)]);
    for invalid in [
        SEQUENCE.to_vec(),
        [SEQUENCE, USER, EXT].concat(),
        [&cfg[..], GROUP].concat(),
        [&cfg[..], &scalable].concat(),
        [&cfg[..], &q].concat(),
        [&cfg[..], I, IC, FIRST].concat(),
    ] {
        assert!(Decoder::from_config(invalid.into()).is_err());
    }
    let mut decoder = Decoder::default();
    assert!(decode(&mut decoder, &[I, IC, FIRST]).is_err());
    decode(&mut decoder, &[&cfg, &reserved, I, IC, &reserved, FIRST]).unwrap();
    let mut bad_chroma = IC.to_vec();
    bad_chroma[7] &= !1;
    let mut bad_top = IC.to_vec();
    bad_top[7] |= 0x80;
    let mut bad_repeat = coding(1);
    bad_repeat[7] |= 2;
    for raw in [
        vec![I, USER, IC, FIRST],
        vec![I, IC, &q, USER, &q, FIRST],
        vec![I, IC, &scalable, FIRST],
        vec![I, IC, FIRST, I, IC, FIRST],
        vec![I, IC, FIRST, END, USER],
        vec![I, &bad_chroma, FIRST],
        vec![I, &bad_top, FIRST],
        vec![I, &bad_repeat, FIRST],
    ] {
        assert!(decode(&mut decoder, &raw).is_err());
    }
    decode(&mut decoder, &[I, IC, FIRST]).unwrap();
}

#[test]
fn dimensions_are_bounded_before_allocating_or_decoding_a_slice() {
    let mut cfg = config(4095, 4095, true, 3).to_vec();
    let mut c = IC.to_vec();
    c[7] &= !1;
    cfg[SEQUENCE.len() + 6] |= 0xa0;
    let err = decode(&mut Decoder::default(), &[&cfg, I, &c, FIRST]).unwrap_err();
    assert!(matches!(
        err,
        VideoError::Limit {
            resource: "image pixels",
            ..
        }
    ));
    cfg[SEQUENCE.len() + 6] = 0x20;
    let err = decode(&mut Decoder::default(), &[&cfg, I, &c, FIRST]).unwrap_err();
    assert!(matches!(
        err,
        VideoError::Limit {
            resource: "padded component samples",
            ..
        }
    ));
}

#[test]
fn temporal_reference_must_match_except_for_low_delay_big_pictures() {
    let mut other = I.to_vec();
    other[5] |= 0x40;
    let pair = &[I, &coding(1), FIRST, &other, &coding(2), FIRST];
    let cfg = config(16, 32, false, 1);
    let mut decoder = Decoder::from_config(cfg.clone()).unwrap();
    assert!(matches!(
        decode(&mut decoder, pair),
        Err(VideoError::Invalid {
            field: "second_field.temporal_reference",
            value: 1
        })
    ));
    let mut low = cfg.to_vec();
    low[SEQUENCE.len() + 9] |= 0x80;
    let mut decoder = Decoder::from_config(low.into()).unwrap();
    let f = decode(&mut decoder, pair).unwrap();
    assert_eq!(f.first_picture().temporal_reference, 0);
    assert_eq!(f.second_field().unwrap().temporal_reference, 1);
}

#[test]
fn misplaced_extensions_are_distinct_from_unsupported_scalable_tools() {
    let cfg = config(16, 16, true, 1);
    let q = bits(0xb5, &[(4, 3), (4, 0)]);
    let scalable = bits(0xb5, &[(4, 5), (4, 13)]);
    let spatial = bits(0xb5, &[(4, 9), (4, 13)]);
    let mut decoder = Decoder::from_config(cfg.clone()).unwrap();
    for ext in [&q[..], IC, EXT, &spatial] {
        assert!(matches!(
            Decoder::from_config([&cfg[..], ext].concat().into()),
            Err(VideoError::Invalid { .. })
        ));
    }
    for ext in [IC, EXT, &scalable] {
        assert!(matches!(
            decode(&mut decoder, &[I, IC, ext, FIRST]),
            Err(VideoError::Invalid { .. })
        ));
    }
    assert!(matches!(
        Decoder::from_config([&cfg[..], &scalable].concat().into()),
        Err(VideoError::Unsupported { .. })
    ));
    assert!(matches!(
        decode(&mut decoder, &[I, IC, &spatial, FIRST]),
        Err(VideoError::Unsupported { .. })
    ));
}

#[test]
fn configuration_checks_image_budget_without_a_picture() {
    let mut cfg = config(4095, 4095, true, 3).to_vec();
    for (extension, resource) in [(0xa0, "image pixels"), (0x20, "padded component samples")] {
        cfg[SEQUENCE.len() + 6] = extension;
        assert!(
            matches!(Decoder::from_config(Bytes::copy_from_slice(&cfg)),Err(VideoError::Limit{resource:what,..}) if what==resource)
        );
    }
}
