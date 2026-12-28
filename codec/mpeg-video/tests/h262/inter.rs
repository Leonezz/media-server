use super::*;

fn missing(result: Result<DecodedFrame, VideoError>, code: &str) {
    let err = result.unwrap_err();
    assert_eq!(err.diagnostic().unwrap().code(), code, "{err:?}");
    assert!(err.source().is_some());
}

fn same_picture(a: &DecodedFrame, b: &DecodedFrame) {
    for plane in [Plane::Luma, Plane::Cb, Plane::Cr] {
        assert!(a.visible_rows(plane).eq(b.visible_rows(plane)), "{plane:?}");
    }
}

fn flat() -> Vec<u8> {
    payload(1, &format!("00001 0 1 1 {DC}"))
}

#[test]
fn replay_consumes_leading_b_updates_without_requiring_the_retired_gop() {
    let cfg = config(16, 16, true, 1);
    let mut decoder = Decoder::from_config(cfg.clone()).unwrap();
    let ac = payload(1, "00100 0 1 1 100 110 10 100 10 100 10 100 10 00 10 00 10");
    let original = decode(&mut decoder, &[I, IC, &ac]).unwrap();
    let mut table = vec![(4, 3), (1, 1), (8, 8)];
    table.extend([(8, 112); 63]);
    table.extend([(1, 0); 3]);
    let update = bits(0xb5, &table);
    let forward = payload(1, "00001 0 1 0010 1 1");
    let b = Bytes::from([B, BC, &update, &forward].concat());
    missing(
        decoder.decode(b.clone(), || false),
        "mpeg_video.missing_reference",
    );
    let mut stop = [false, true].into_iter();
    assert!(matches!(
        decoder.advance_references(b.clone(), || stop.next().unwrap_or(true)),
        Err(VideoError::Cancelled)
    ));
    let mut clean = Decoder::from_config(cfg.clone()).unwrap();
    let p = Bytes::from([P, PC, &payload(1, "00001 0 1 001 1 1")].concat());
    assert!(matches!(
        clean.advance_references(p.clone(), || false),
        Err(VideoError::Macroblock(_))
    ));
    let baseline = decode(&mut decoder, &[I, IC, &ac]).unwrap();
    same_picture(&original, &baseline);
    let mut decoder = Decoder::default();
    decoder
        .advance_references(Bytes::from([&cfg[..], I, IC, &ac].concat()), || false)
        .unwrap();
    decoder.advance_references(b, || false).unwrap();
    same_picture(&original, &decoder.decode(p.clone(), || false).unwrap());
    let next = decode(&mut decoder, &[I, IC, &ac]).unwrap();
    assert_ne!(bytes(&original, Plane::Luma), bytes(&next, Plane::Luma));
    same_picture(&next, &decode(&mut clean, &[I, IC, &update, &ac]).unwrap());
    decoder
        .advance_references(Bytes::from([B, BC, &forward, END].concat()), || false)
        .unwrap();
    assert!(matches!(
        decoder.decode(p, || false),
        Err(VideoError::Missing {
            syntax: "active sequence"
        })
    ));
}

#[test]
fn b_directions_average_two_display_neighbours_without_displacing_either() {
    let mut d = Decoder::from_config(config(16, 16, true, 1)).unwrap();
    let forward = payload(1, "00001 0 1 0010 1 1");
    let backward = payload(1, "00001 0 1 010 1 1");
    let both = payload(1, "00001 0 1 10 1 1 1 1");
    let copy = payload(1, "00001 0 1 001 1 1");
    missing(
        decode(&mut d, &[P, PC, &copy]),
        "mpeg_video.missing_reference",
    );
    let i = decode(&mut d, &[I, IC, FIRST]).unwrap();
    missing(
        decode(&mut d, &[B, BC, &forward]),
        "mpeg_video.missing_reference",
    );
    same_picture(&i, &decode(&mut d, &[B, BC, &backward]).unwrap());
    let p = decode(
        &mut d,
        &[P, PC, &payload(1, &format!("00001 0 1 00011 {DC}"))],
    )
    .unwrap();
    let b = decode(&mut d, &[B, BC, &both]).unwrap();
    for plane in [Plane::Luma, Plane::Cb, Plane::Cr] {
        for ((a, c), v) in bytes(&i, plane)
            .into_iter()
            .zip(bytes(&p, plane))
            .zip(bytes(&b, plane))
        {
            assert_eq!(u16::from(v), (u16::from(a) + u16::from(c)).div_ceil(2));
        }
    }
    same_picture(&i, &decode(&mut d, &[B, BC, &forward]).unwrap());
    same_picture(&p, &decode(&mut d, &[B, BC, &backward]).unwrap());
    same_picture(&p, &decode(&mut d, &[P, PC, &copy]).unwrap());
}

#[test]
fn closed_or_broken_groups_drop_past_predictions_but_open_repeats_keep_them() {
    let cfg = config(16, 16, true, 1);
    let f = payload(1, "00001 0 1 0010 1 1");
    let b = payload(1, "00001 0 1 010 1 1");
    for flags in [0, 0x20, 0x40, 0x60] {
        let mut group = GROUP.to_vec();
        group[7] = flags;
        let mut d = Decoder::default();
        let past = decode(&mut d, &[&cfg, I, IC, FIRST]).unwrap();
        let future = decode(&mut d, &[&cfg, &group, I, IC, &flat()]).unwrap();
        let result = decode(&mut d, &[B, BC, &f]);
        if flags == 0 {
            same_picture(&past, &result.unwrap());
        } else {
            missing(result, "mpeg_video.missing_reference");
        }
        same_picture(&future, &decode(&mut d, &[B, BC, &b]).unwrap());
    }
}

// §6.1.1.6 requires the same display extension at every repeat when
// initially present. Do not carry metadata or references across a change.
#[test]
fn repeated_display_extension_must_match_including_its_presence() {
    let cfg = config(16, 16, true, 1);
    let display = |w| bits(0xb5, &[(4, 2), (3, 5), (1, 0), (14, w), (1, 1), (14, 16)]);
    let original = display(16);
    let mut d = Decoder::default();
    let i = decode(&mut d, &[&cfg, &original, I, IC, FIRST]).unwrap();
    let copy = payload(1, "00001 0 1 001 1 1");
    for replacement in [&[][..], &display(14)] {
        missing(
            decode(&mut d, &[&cfg, replacement, P, PC, &copy]),
            "mpeg_video.missing_reference",
        );
    }
    let p = decode(&mut d, &[&cfg, &original, P, PC, &copy]).unwrap();
    same_picture(&i, &p);
    assert_eq!(p.display().unwrap().display_horizontal_size, 16);
    let reset = decode(&mut d, &[&cfg, I, IC, FIRST]).unwrap();
    assert!(reset.display().is_none());
    missing(
        decode(&mut d, &[&cfg, &original, P, PC, &copy]),
        "mpeg_video.missing_reference",
    );
}

#[test]
fn reference_updates_are_atomic_with_format_changes_cancellation_and_picture_errors() {
    let mut d = Decoder::default();
    let cfg = config(16, 16, true, 1);
    let i = decode(&mut d, &[&cfg, I, IC, FIRST]).unwrap();
    let copy = payload(1, "00001 0 1 001 1 1");
    let invalid = payload(1, "00001 0 1 001 010 0 1");
    missing(
        decode(&mut d, &[P, PC, &invalid]),
        "mpeg_video.motion_bounds",
    );
    missing(
        decode(&mut d, &[&config(15, 16, true, 1), P, PC, &copy]),
        "mpeg_video.missing_reference",
    );
    assert!(decode(&mut d, &[GROUP, P, PC, &copy]).is_err());
    assert!(decode(&mut d, &[&cfg, B, BC, &copy]).is_err());
    let mut calls = 0;
    let error = d
        .decode(Bytes::from([I, IC, &flat(), END].concat()), || {
            calls += 1;
            calls == 4
        })
        .unwrap_err();
    assert!(matches!(error, VideoError::Cancelled));
    same_picture(&i, &decode(&mut d, &[P, PC, &copy, END]).unwrap());
    missing(
        decode(&mut d, &[&cfg, P, PC, &copy]),
        "mpeg_video.missing_reference",
    );
}

fn p_field(structure: u8) -> Vec<u8> {
    let mut c = coding(structure);
    c[4] = 0x82;
    c[5] = 0x2f;
    c
}

fn p_zero_time() -> Vec<u8> {
    let mut p = P.to_vec();
    p[5] &= 0x3f;
    p
}

#[test]
fn mixed_i_p_pair_references_only_the_just_reconstructed_field() {
    let mut d = Decoder::from_config(config(16, 32, false, 1)).unwrap();
    let p = p_zero_time();
    let t = coding(1);
    let b = coding(2);
    decode(&mut d, &[I, &t, &flat(), I, &b, &flat()]).unwrap();
    let predicted = p_field(2);
    for words in ["01 1 1 1", "10 0 1 1 1 1 1", "11 1 0 1 11"] {
        let v = payload(1, &format!("00001 0 1 001 {words}"));
        let err = decode(&mut d, &[I, &t, FIRST, &p, &predicted, &v]).unwrap_err();
        let reason = err.diagnostic().unwrap();
        assert_eq!(reason.code(), "mpeg_video.invalid");
        assert_eq!(
            reason.fields(),
            VideoError::Invalid {
                field: "I/P field prediction",
                value: 1
            }
            .diagnostic()
            .unwrap()
            .fields(),
            "{words}"
        );
        assert!(err.source().is_some());
    }
    let f = decode(
        &mut d,
        &[
            I,
            &t,
            FIRST,
            &p,
            &predicted,
            &payload(1, "00001 0 1 001 01 0 1 1"),
        ],
    )
    .unwrap();
    assert_eq!(f.first_picture().kind, PictureType::Intra);
    assert_eq!(f.second_field().unwrap().kind, PictureType::Predictive);
    for plane in [Plane::Luma, Plane::Cb, Plane::Cr] {
        let mut rows = f.visible_rows(plane);
        while let Some(top) = rows.next() {
            assert_eq!(top, rows.next().unwrap());
        }
    }
    assert_eq!(bytes(&f, Plane::Cr), [64; 128]);
}

#[test]
fn split_fields_and_dual_prime_combine_the_selected_reference_lines() {
    let mut d = Decoder::from_config(config(16, 32, false, 1)).unwrap();
    let top = coding(1);
    let bottom = coding(2);
    let a = p_field(1);
    let b = p_field(2);
    let seed = [I, &top, FIRST, I, &bottom, &flat()];
    decode(&mut d, &seed).unwrap();
    // First P field takes the upper half from top and lower from bottom.
    // Its companion selects the first P field for both halves.
    let split = payload(1, "00001 0 1 001 10 0 1 1 1 1 1");
    let use_first = payload(1, "00001 0 1 001 01 0 1 1");
    let f = decode(&mut d, &[P, &a, &split, P, &b, &use_first]).unwrap();
    for (n, row) in f.visible_rows(Plane::Cr).enumerate() {
        assert_eq!(row, [if n < 8 { 64 } else { 128 }; 8]);
    }
    decode(&mut d, &seed).unwrap();
    // dmvector[y]=+1 cancels the top-field vertical correction.
    // dmvector[y]=-1 cancels it for the bottom field, which blends
    // the old bottom and the new top, not the old top.
    let dt = payload(1, "00001 0 1 001 11 1 0 1 10");
    let db = payload(1, "00001 0 1 001 11 1 0 1 11");
    let f = decode(&mut d, &[P, &a, &dt, P, &b, &db]).unwrap();
    for (n, row) in f.visible_rows(Plane::Cr).enumerate() {
        assert_eq!(row, [if n % 2 == 0 { 96 } else { 112 }; 8]);
    }
}

#[test]
fn negative_half_samples_and_chroma_scaling_use_different_rounding_rules() {
    let mut d = Decoder::from_config(config(32, 32, true, 1)).unwrap();
    let pad = payload(1, &format!("00001 0 011 1 {DC}"));
    let mut lower = FIRST.to_vec();
    lower[3] = 2;
    let mut last = pad.clone();
    last[3] = 2;
    let i = decode(&mut d, &[I, IC, FIRST, &pad, &lower, &last]).unwrap();
    // Top left (+1,+1), top right (0,0), bottom left (0,0), bottom
    // right (-1,-1), each in half-luma units. All chroma shifts cancel.
    let upper = payload(1, "00001 0 1 001 010 0 010 0 1 001 011 0 011 0");
    let lower = payload(2, "00001 0 1 001 1 1 1 001 011 0 011 0");
    let f = decode(&mut d, &[P, PC, &upper, &lower]).unwrap();
    let src = bytes(&i, Plane::Luma);
    for (index, v) in bytes(&f, Plane::Luma).into_iter().enumerate() {
        let (x, y) = (index % 32, index / 32);
        let dir = if x < 16 && y < 16 {
            1
        } else if x >= 16 && y >= 16 {
            -1
        } else {
            0
        };
        let sum: u16 = [0, dir, 32 * dir, 33 * dir]
            .into_iter()
            .map(|off| u16::from(src[index.checked_add_signed(off).unwrap()]))
            .sum();
        assert_eq!(u16::from(v), (sum + 2) / 4);
    }
    assert_eq!(bytes(&i, Plane::Cr), bytes(&f, Plane::Cr));
}

#[test]
fn skipped_macroblocks_predict_inside_a_slice_and_gaps_between_slices_are_rejected() {
    let mut d = Decoder::from_config(config(48, 16, true, 1)).unwrap();
    let middle = payload(1, &format!("00001 0 011 1 {DC}"));
    // The third address is 010 rather than 1. Use distinct chroma at
    // the middle/right boundary so accidental prediction reuse is visible.
    let right = payload(
        1,
        "00001 0 010 1 00 1 10 100 10 100 10 100 10 00 10 01 0 10",
    );
    let i = decode(&mut d, &[I, IC, FIRST, &middle, &right]).unwrap();
    let skip = payload(1, "00001 0 1 001 010 1 1 011 001 1 1");
    let p = decode(&mut d, &[P, PC, &skip]).unwrap();
    assert_eq!(
        bytes(&i, Plane::Luma)[16..48],
        bytes(&p, Plane::Luma)[16..48]
    );
    let b = decode(
        &mut d,
        &[B, BC, &payload(1, "00001 0 1 0010 010 1 011 010 1 1")],
    )
    .unwrap();
    // The skipped B macroblock keeps +1 half sample from the first one.
    assert_eq!(bytes(&i, Plane::Luma)[31], 128);
    assert_eq!(bytes(&b, Plane::Luma)[31], 129);
    let both = decode(
        &mut d,
        &[B, BC, &payload(1, "00001 0 1 10 1 1 1 1 011 10 1 1 1 1")],
    )
    .unwrap();
    // The right edge of the first P block averages 64 and 128.
    // Combining this with the I block averages 96 and 64 again.
    for row in p.visible_rows(Plane::Cr) {
        assert_eq!(row[7], 96);
    }
    for row in both.visible_rows(Plane::Cr) {
        assert_eq!(row[..7], [64; 7]);
        assert_eq!(row[7], 80);
        assert_eq!(row[8..16], [128; 8]);
        assert_eq!(row[16..], [127; 8]);
    }
    let a = payload(1, "00001 0 1 001 1 1");
    let c = payload(1, "00001 0 010 001 1 1");
    assert!(matches!(
        decode(&mut d, &[P, PC, &a, &c]),
        Err(VideoError::Coverage {
            expected: 1,
            actual: 2
        })
    ));
}

#[test]
fn motion_predictors_wrap_but_out_of_range_deltas_do_not() {
    let mut d = Decoder::from_config(config(32, 16, true, 1)).unwrap();
    let right = payload(1, &format!("00001 0 011 1 {DC}"));
    let i = decode(&mut d, &[I, IC, FIRST, &right]).unwrap();
    let mut c = PC.to_vec();
    c[4] = 0x81;
    c[5] = 0x1f;
    // +15 then +1 wraps to -16 in the second macroblock. A single
    // differential of +16 itself is forbidden by §7.6.3.1.
    let invalid = payload(1, "00001 0 1 001 00000011000 1 1 001 1 1");
    missing(
        decode(&mut d, &[P, &c, &invalid]),
        "mpeg_video.motion_range",
    );
    let valid = payload(1, "00001 0 1 001 00000011010 1 1 001 010 1");
    let p = decode(&mut d, &[P, &c, &valid]).unwrap();
    for (src, out) in i.visible_rows(Plane::Luma).zip(p.visible_rows(Plane::Luma)) {
        assert_eq!(out[16..], src[8..24]);
    }
}

#[test]
fn uncoded_inter_blocks_retain_prediction_and_large_signed_residuals_clip_once() {
    for (bits, sample) in [("100000000001", 0), ("011111111111", 255)] {
        let mut d = Decoder::default();
        let i = decode(&mut d, &[&config(16, 16, true, 1), I, IC, FIRST]).unwrap();
        let residual = payload(1, &format!("11111 0 1 01 1010 000001 000000 {bits} 10"));
        let p = decode(&mut d, &[P, PC, &residual]).unwrap();
        for (y, (a, b)) in i
            .visible_rows(Plane::Luma)
            .zip(p.visible_rows(Plane::Luma))
            .enumerate()
        {
            for x in 0..16 {
                assert_eq!(b[x], if x < 8 && y < 8 { sample } else { a[x] });
            }
        }
        assert_eq!(bytes(&i, Plane::Cr), bytes(&p, Plane::Cr));
    }
}

#[test]
fn frame_field_prediction_selects_reference_parity_and_rejects_excessive_vertical_pmv() {
    let mut d = Decoder::from_config(config(16, 32, false, 1)).unwrap();
    let flat = flat();
    decode(&mut d, &[I, &coding(1), FIRST, I, &coding(2), &flat]).unwrap();
    let c = p_field(3);
    // A value of +16 is encodable with f_code=2 but would store
    // a vertical field PMV of 32 in a frame picture.
    let bad = payload(1, "00001 0 1 001 01 0 1 0000010110 1 1 1 1");
    missing(decode(&mut d, &[P, &c, &bad]), "mpeg_video.motion_range");
    let swapped = |line| payload(line, "00001 0 1 001 01 1 1 1 0 1 1");
    let f = decode(&mut d, &[P, &c, &swapped(1), &swapped(2)]).unwrap();
    for (n, row) in f.visible_rows(Plane::Cr).enumerate() {
        assert_eq!(row, [if n % 2 == 0 { 128 } else { 64 }; 8]);
    }
}

#[test]
fn concealment_advances_predictors_without_reading_missing_or_outside_references() {
    let mut d = Decoder::from_config(config(32, 16, true, 1)).unwrap();
    let mut c = PC.to_vec();
    c[7] |= 0x20;
    // An intra macroblock may carry a concealment vector of -1,
    // followed by the required marker. The second macroblock
    // adds +1 to it, producing a valid zero vector at the right edge.
    let right = payload(1, &format!("00001 0 011 1 {DC}"));
    decode(&mut d, &[I, IC, FIRST, &right]).unwrap();
    let good = payload(1, &format!("00001 0 1 00011 011 0 1 1 {DC} 1 001 010 0 1"));
    let f = decode(&mut d, &[P, &c, &good]).unwrap();
    assert_eq!(bytes(&f, Plane::Luma), [128; 32 * 16]);
    let no_ref = payload(
        1,
        &format!("00001 0 1 00011 011 0 1 1 {DC} 1 00011 1 1 1 {DC}"),
    );
    let mut fresh = Decoder::from_config(config(32, 16, true, 1)).unwrap();
    decode(&mut fresh, &[P, &c, &no_ref]).unwrap();
}
