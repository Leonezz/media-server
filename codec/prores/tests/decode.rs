#![cfg(feature = "decode")]
use bytes::Bytes;
use codec_prores::{
    Alpha, Field, ProResError,
    decode::{AlphaLayout, AlphaSamples, BlockLayout, Coefficients, ColorPlane, decode},
};
use wire_codec::{
    BitHit, BitPos, SyntaxTree, SyntaxValue, WireDecodeWith, WireInspect, WireInspectWith,
};

// A default-matrix, one-macroblock 4:2:2 picture. The entropy partitions
// consist solely of 100000 (DC 0), 1000 (delta 0), and any remaining
// delta zeros (1). No encoder or decoder is needed to construct it.
const FLAT: &[u8] = &[
    0, 0, 0, 50, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16, 0x80,
    0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2, 0x82, 0x30,
    0x82, 0, 0x82, 0,
];

fn cover(tree: &SyntaxTree, bits: u64) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), bits);
    for parent in &tree.nodes {
        let mut pos = parent.span.start;
        let mut children = tree
            .nodes
            .iter()
            .filter(|c| c.parent == Some(parent.id))
            .peekable();
        if children.peek().is_none() {
            continue;
        }
        for ch in children {
            assert_eq!(ch.span.start, pos);
            pos = ch.span.end;
        }
        assert_eq!(pos, parent.span.end);
    }
}

fn check(tree: &SyntaxTree, path: &str, bit: usize, len: u64, value: u64) {
    let n = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path} {tree}"));
    assert_eq!(n.value, SyntaxValue::UInt(value));
    assert_eq!(n.span.start, BitPos::from_total_bits(0, bit));
    assert_eq!(n.span.wire_bits(), len);
    assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
}

#[test]
fn ramp_and_scan_order_are_in_the_entropy_partition() {
    // After the four DCs, one zero-length run, level 1 and negative sign.
    let raw = [0x82, 0x3e, 0, 0, 0];
    for (field, index) in [(Field::Progressive, 1), (Field::Bottom, 8)] {
        let ctx = BlockLayout { field, blocks: 4 };
        let r = Coefficients::inspect_slice_with(&raw, ctx);
        let v = r.parsed.unwrap();
        assert_eq!(v, Coefficients::decode_with_exact(&raw[..], ctx).unwrap());
        assert_eq!(v.blocks[0][index], -1);
        assert_eq!(v.blocks.iter().flatten().filter(|&&v| v != 0).count(), 1);
        cover(&r.tree, 40);
        check(&r.tree, "data.first_dc_coeff.suffix", 1, 5, 0);
        check(&r.tree, "data.dc_coeff_difference[1].suffix", 7, 3, 0);
        check(&r.tree, "data.padding_byte[2].zero_byte", 32, 8, 0);
        for i in 0..2 {
            let r = Coefficients::inspect_slice_with(&raw[..i], ctx);
            assert!(r.parsed.is_err());
            assert!(Coefficients::decode_with_exact(&raw[..i], ctx).is_err());
            assert!(!r.tree.diagnostics.is_empty());
        }
        assert!(Coefficients::decode_with_exact(&[0x82, 0x30, 0, 0, 0, 0][..], ctx).is_err());
    }
}

#[test]
fn lossless_alpha_uses_modulo_and_signed_deltas() {
    // -1 + 0 (mod 256), single, -3, single.
    let ctx = AlphaLayout::exact(Alpha::Eight, 2).unwrap();
    let raw = [0x80, 0x4b];
    let r = AlphaSamples::inspect_slice_with(&raw, ctx);
    let v = r.parsed.unwrap();
    assert_eq!(v.samples, [255, 252]);
    assert_eq!(v, AlphaSamples::decode_with_exact(&raw[..], ctx).unwrap());
    cover(&r.tree, 16);
    check(&r.tree, "data.entry[0].delta", 1, 8, 0);
    check(&r.tree, "data.entry[1].abs_minus_one", 11, 3, 2);
    for (i, (difference, single)) in [(0..9, 9..10), (10..15, 15..16)].into_iter().enumerate() {
        let trace = ctx.trace(Bytes::copy_from_slice(&raw), i).unwrap();
        assert_eq!(trace.value, v.samples[i]);
        assert_eq!(trace.run.count(), 1);
        assert_eq!(trace.run_field(), single);
        assert_eq!(
            (trace.difference_bits, trace.run_bits),
            (difference, single)
        );
    }
    // A one-sample context cannot silently accept another sample.
    assert!(
        AlphaSamples::decode_with_exact(&raw[..], AlphaLayout::exact(Alpha::Eight, 1).unwrap())
            .is_err()
    );
}

#[test]
fn selected_alpha_run_crosses_a_row_and_matches_the_physical_syntax() {
    use codec_prores::decode::{AlphaDifference, AlphaRun, LongRun, ShortRun};
    // Modulo +12 for 15 samples, short -3 for 17 more. The second
    // run begins at column 15 and spans the entire next row.
    let raw = Bytes::from(pack("1 00001100 0 1110 0 010 1 0 0000 00000010000"));
    let layout = AlphaLayout::slice(Alpha::Eight, 1, 2).unwrap();
    let report = AlphaSamples::inspect_bytes_with(raw.clone(), layout);
    let decoded = report.parsed.unwrap();
    cover(&report.tree, 40);
    check(&report.tree, "data.entry[0].short_run", 10, 4, 14);
    check(&report.tree, "data.entry[1].abs_minus_one", 15, 3, 2);
    check(&report.tree, "data.entry[1].long_run", 24, 11, 16);
    assert_eq!(
        report
            .tree
            .find_by_path("data.entry[0].short_run")
            .unwrap()
            .desc,
        ShortRun::F.short_run.descriptor()
    );
    assert_eq!(
        report
            .tree
            .find_by_path("data.entry[1].long_run")
            .unwrap()
            .desc,
        LongRun::F.long_run.descriptor()
    );
    for (i, &sample) in decoded.samples.iter().enumerate() {
        let trace = layout.trace(raw.clone(), i).unwrap();
        assert_eq!((trace.selected, trace.value), (i, sample));
        if i < 15 {
            assert_eq!((trace.entry, trace.first, trace.run.count()), (0, 0, 15));
            assert_eq!(
                (trace.previous, trace.difference.value(), sample),
                (None, 12, 11)
            );
            assert!(matches!(trace.run, AlphaRun::Short(_)));
            assert!(matches!(trace.difference, AlphaDifference::Modulo(_)));
            assert_eq!(
                (trace.difference_field(), trace.run_field()),
                (1..9, 10..14)
            );
            assert_eq!((trace.difference_bits, trace.run_bits), (0..9, 9..14));
        } else {
            assert_eq!((trace.entry, trace.first, trace.run.count()), (1, 15, 17));
            assert_eq!(
                (trace.previous, trace.difference.value(), sample),
                (Some(11), -3, 8)
            );
            assert!(matches!(trace.run, AlphaRun::Long(_)));
            assert!(matches!(trace.difference, AlphaDifference::Short(_)));
            assert_eq!(
                (trace.difference_field(), trace.run_field()),
                (15..18, 24..35)
            );
            assert_eq!((trace.difference_bits, trace.run_bits), (14..19, 19..35));
        }
    }
    for cut in 0..raw.len() {
        let mut split = std::collections::VecDeque::with_capacity(raw.len());
        let prefix = split.capacity() - cut;
        split.resize(prefix, 0);
        split.extend(&raw[..cut]);
        split.drain(..prefix);
        split.extend(&raw[cut..]);
        assert_eq!(
            split.as_slices().1.len(),
            if cut == 0 { 0 } else { raw.len() - cut }
        );
        assert_eq!(
            AlphaSamples::decode_with_exact(split, layout).unwrap(),
            decoded
        );
        // Even the first entry may not escape a later truncation.
        let bytes = raw.slice(..cut);
        let error = layout.trace(bytes.clone(), 0).unwrap_err();
        let inspection = AlphaSamples::inspect_bytes_with(bytes.clone(), layout);
        assert!(!inspection.tree.diagnostics.is_empty());
        assert_eq!(
            inspection.parsed.unwrap_err().to_string(),
            error.to_string()
        );
        assert_eq!(
            AlphaSamples::decode_with_exact(bytes, layout)
                .unwrap_err()
                .to_string(),
            error.to_string()
        );
    }
    let mut trailing = raw.to_vec();
    trailing.push(0);
    assert!(layout.trace(trailing.into(), 0).is_err());
    assert!(layout.trace(raw, 32).is_err());
}

#[test]
fn sixteen_bit_negative_differences_and_modulo_wrap_keep_the_full_precision() {
    // -1 - 64, +65 modulo 65536, -1, then +2 modulo 65536.
    let raw = Bytes::from(pack(
        "0 111111 1 1 1 0000000001000001 1 0 000000 1 1 1 0000000000000010 1",
    ));
    let layout = AlphaLayout::exact(Alpha::Sixteen, 4).unwrap();
    let report = AlphaSamples::inspect_bytes_with(raw.clone(), layout);
    let expected = [65471, 0, 65535, 1];
    assert_eq!(report.parsed.unwrap().samples, expected);
    cover(&report.tree, 56);
    for (i, value) in expected.into_iter().enumerate() {
        let run = layout.trace(raw.clone(), i).unwrap();
        assert_eq!(run.value, value);
        assert_eq!(run.previous, i.checked_sub(1).map(|p| expected[p]));
        assert_eq!(run.difference.value(), [-64, 65, -1, 2][i]);
    }
}

#[test]
fn invalid_alpha_lengths_are_rejected_even_in_a_later_padding_run() {
    use wire_codec::NodeStatus;
    let layout = AlphaLayout::slice(Alpha::Eight, 1, 1).unwrap();
    for (ctx, text, path) in [
        (
            AlphaLayout::exact(Alpha::Eight, 2).unwrap(),
            "00000 0 0010",
            "data.entry[0].short_run",
        ),
        (layout, "00000 0 0000 00000001111", "data.entry[0].long_run"),
        // The first run fills the only visible row. The 241 remaining
        // samples would overrun the padded 16x16 raster by one.
        (
            layout,
            "00000 0 1111 00000 0 0000 00011110000",
            "data.entry[1].long_run",
        ),
    ] {
        let raw = Bytes::from(pack(text));
        let report = AlphaSamples::inspect_bytes_with(raw.clone(), ctx);
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert!(report.tree.diagnostics.iter().any(|d| d.span == node.span));
        for error in [
            report.parsed.unwrap_err(),
            AlphaSamples::decode_with_exact(raw.clone(), ctx).unwrap_err(),
            ctx.trace(raw, 0).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                ProResError::Invalid {
                    field: "alpha_run",
                    ..
                }
            ));
        }
    }
}

#[test]
fn alpha_selection_is_bounded_and_never_addresses_bottom_padding() {
    let all = Bytes::from(pack("0 111111 0 0 0000 11111111111"));
    let layout = AlphaLayout::slice(Alpha::Sixteen, 8, 1).unwrap();
    let trace = layout.trace(all.clone(), 127).unwrap();
    assert_eq!((trace.value, trace.run.count()), (63, 2048));
    assert_eq!((trace.difference_bits, trace.run_bits), (0..8, 8..24));
    assert!(layout.trace(all.clone(), 128).is_err());
    assert!(matches!(
        AlphaLayout::exact(Alpha::Eight, 2049),
        Err(ProResError::Limit {
            resource: "alpha samples",
            ..
        })
    ));
    assert!(matches!(
        AlphaLayout::exact(Alpha::Sixteen, 1)
            .unwrap()
            .trace(vec![0; 65536].into(), 0),
        Err(ProResError::Limit {
            resource: "component bytes",
            ..
        })
    ));
    assert!(AlphaLayout::exact(Alpha::None, 1).is_err());
    assert!(AlphaLayout::slice(Alpha::None, 1, 1).is_err());
    assert!(AlphaLayout::exact(Alpha::Eight, 0).is_err());
    let frame = decode(Bytes::from_static(FLAT), &mut || false)
        .unwrap()
        .frame;
    assert!(frame.slice_at(0, 0).unwrap().alpha(Bytes::new()).is_err());
}

#[test]
fn alpha_at_the_right_crop_is_relative_to_the_last_slice() {
    // 9 macroblocks form an 8+1 row. The last slice stores 16
    // columns per line even though only 12 are visible.
    let mut raw = FLAT[..28].to_vec();
    raw[11] = 1;
    raw[17] = 140;
    raw[19] = 9;
    raw[20] = 0xc0;
    raw[25] = 1;
    raw.extend([0x40, 0, 0, 0, 40, 0, 2, 0x30, 0, 14, 0, 14]);
    for bits in ["00000 0 0000 11111111111", "00010 0 0000 00011111111"] {
        raw.extend([0x40, 1, 0, 1, 0, 1, 0, 1, 0x80, 0x81, 0x82]);
        raw.extend(pack(bits));
    }
    raw[3] = raw.len() as u8;
    let raw = Bytes::from(raw);
    let frame = codec_prores::ProResFrame::inspect_slice(&raw)
        .parsed
        .unwrap();
    for (x, slice, selected, value) in [(127, 0, 1151, 0), (128, 1, 128, 1), (139, 1, 139, 1)] {
        let at = frame.slice_at(x, 8).unwrap();
        let run = at
            .alpha(raw.slice(at.slice.alpha.unwrap().range()))
            .unwrap();
        assert_eq!(
            (at.index, run.selected, run.value),
            (slice, selected, value)
        );
    }
    assert!(frame.slice_at(140, 8).is_none());
}

#[test]
fn alpha_coordinates_keep_field_parity_and_coded_stride_at_the_crop() {
    for mode in [0xc4, 0xc8] {
        let mut raw = FLAT[..28].to_vec();
        raw[11] = 1;
        raw[17] = 15;
        raw[19] = 17;
        raw[20] = mode;
        raw[25] = 2;
        for delta in [0x40, 0x60] {
            let start = raw.len();
            raw.extend_from_slice(&FLAT[28..38]);
            raw.extend_from_slice(&[
                0x40, 5, 0, 2, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30,
            ]);
            raw.extend_from_slice(&[0x80 | delta >> 1, 0, 0, 0x7f, 0x80]);
            raw[start + 4] = (raw.len() - start) as u8;
            raw[start + 9] = (raw.len() - start - 10) as u8;
        }
        raw[3] = raw.len() as u8;
        let raw = Bytes::from(raw);
        let picture = decode(raw.clone(), &mut || false).unwrap();
        let alpha = picture.alpha.unwrap();
        assert!(picture.frame.slice_at(15, 0).is_none());
        for y in 0..17 {
            let at = picture.frame.slice_at(14, y).unwrap();
            let first = (y % 2 == 0) == (mode == 0xc4);
            assert_eq!(at.index, usize::from(!first));
            let part = at.slice.alpha.unwrap().range();
            let trace = at.alpha(raw.slice(part.clone())).unwrap();
            assert_eq!(trace.selected, (y as usize / 2) * 16 + 14);
            assert_eq!(trace.value, if first { 0x3fff } else { 0x5fff });
            assert_eq!(trace.value, alpha[15 * y as usize + 14]);
            assert_eq!(trace.run.count(), 256);
            assert_eq!((trace.difference_bits, trace.run_bits), (0..17, 17..33));
            assert!(at.alpha(raw.clone()).is_err());
            let mut hidden = at;
            hidden.field_point.1 = if y % 2 == 0 { 9 } else { 8 };
            assert!(hidden.alpha(raw.slice(part.clone())).is_err());
            hidden.field_point = (15, at.field_point.1);
            assert!(hidden.alpha(raw.slice(part.clone())).is_err());
            let mut corrupt = raw.slice(part.clone()).to_vec();
            corrupt[4] |= 1; // Selected value intact, nonzero alignment after the run.
            assert!(
                matches!(at.alpha(corrupt.into()), Err(ProResError::Partition { offset, .. }) if offset == part.start)
            );
        }
    }
}

#[test]
fn reconstructs_cropped_planes_and_cancels_before_publishing() {
    let mut raw = FLAT.to_vec();
    raw[17] = 15;
    raw[19] = 9;
    let out = decode(Bytes::from(raw), &mut || false).unwrap();
    assert_eq!(out.bit_depth, 10);
    assert_eq!(out.y, vec![512; 15 * 9]);
    assert_eq!(out.cb, vec![512; 8 * 9]);
    assert_eq!(out.cr, out.cb);
    assert!(out.alpha.is_none());
    let mut calls = 0;
    assert!(matches!(
        decode(Bytes::from_static(FLAT), &mut || {
            calls += 1;
            calls >= 2
        }),
        Err(ProResError::Cancelled)
    ));
}

fn pack(bits: &str) -> Vec<u8> {
    let b = bits.bytes().filter(|&v| v != b' ').collect::<Vec<_>>();
    b.chunks(8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0u8, |n, (i, &ch)| n | ((ch - b'0') << (7 - i)))
        })
        .collect()
}

#[test]
fn grayscale_requires_both_chroma_partitions_to_be_absent() {
    let mut raw = FLAT[..46].to_vec();
    raw[3] = 46;
    raw[32] = 18;
    raw[37] = 8;
    raw[43] = 0;
    raw[44] = 0xa2; // +4, repeated
    let out = decode(Bytes::from(raw.clone()), &mut || false).unwrap();
    assert_eq!(out.y, vec![515; 256]);
    assert_eq!(out.cb, vec![512; 128]);
    assert_eq!(out.cr, out.cb);
    let s = &out.frame.pictures[0].slices[0];
    assert_eq!(s.cb.range(), 46..46);
    assert_eq!(s.cr.range(), 46..46);
    raw[43] = 1;
    assert!(decode(Bytes::from(raw), &mut || false).is_err());
    let mut only_cr = FLAT.to_vec();
    only_cr[43] = 0;
    assert!(decode(Bytes::from(only_cr), &mut || false).is_err());
}

#[test]
fn chroma_444_visits_columns_before_rows() {
    let mut raw = FLAT[..44].to_vec();
    raw[3] = 53;
    raw[11] = 1;
    raw[20] = 0xc0;
    raw[32] = 25;
    raw[37] = 15;
    raw[39] = 8;
    raw[41] = 3;
    raw[43] = 3;
    let coeffs = pack("100000 010000 010000 010000");
    raw.extend(coeffs.repeat(3));
    let raw = Bytes::from(raw);
    let out = decode(raw.clone(), &mut || false).unwrap();
    let at = out.frame.slice_at(9, 2).unwrap();
    for (plane, index, value) in [
        (ColorPlane::Y, 1, 2064),
        (ColorPlane::Cb, 2, 2080),
        (ColorPlane::Cr, 2, 2080),
    ] {
        let trace = at
            .block(plane, raw.slice(plane.partition(at.slice).range()))
            .unwrap();
        assert_eq!(
            (trace.index, trace.origin, trace.selected),
            (index, (8, 0), 17)
        );
        assert_eq!(trace.samples, [value; 64]);
        assert_eq!(trace.unclipped, [i64::from(value); 64]);
        // Each 010000 adds four quantized DC levels.
        assert_eq!(trace.levels.unwrap()[0], 4 * index as i32);
        assert!(at.block(plane, raw.clone()).is_err());
    }
    assert_eq!(out.bit_depth, 12);
    let corners = |p: &[u16]| [p[0], p[8], p[128], p[136]];
    assert_eq!(corners(&out.y), [2048, 2064, 2080, 2096]);
    assert_eq!(corners(&out.cb), [2048, 2080, 2064, 2096]);
    assert_eq!(out.cr, out.cb);
}

#[test]
fn weaves_both_field_orders_without_losing_an_odd_last_line() {
    for (mode, top, bottom) in [(0x84, 520, 504), (0x88, 504, 520)] {
        let mut raw = FLAT.to_vec();
        raw.extend_from_slice(&FLAT[28..]);
        raw[3] = 72;
        raw[19] = 17;
        raw[20] = mode;
        for (offset, dc) in [(0, 0xa2), (22, 0x9e)] {
            raw[39 + offset] = 16;
            raw[44 + offset] = dc;
        }
        let raw = Bytes::from(raw);
        let out = decode(raw.clone(), &mut || false).unwrap();
        assert!(out.frame.slice_at(16, 0).is_none());
        assert!(out.frame.slice_at(15, 17).is_none());
        for y in [0, 1, 15, 16] {
            let at = out.frame.slice_at(15, y).unwrap();
            let is_top = y % 2 == 0;
            assert_eq!(at.index, usize::from(is_top != (mode == 0x84)));
            assert_eq!(at.field, if is_top { Field::Top } else { Field::Bottom });
            let trace = at
                .block(ColorPlane::Y, raw.slice(at.slice.luma.range()))
                .unwrap();
            assert_eq!(trace.origin, (8, y / 16 * 8));
            assert_eq!(trace.selected, ((y / 2 % 8) * 8 + 7) as usize);
            assert_eq!(trace.samples, [if is_top { top } else { bottom }; 64]);
            let chroma = at
                .block(ColorPlane::Cb, raw.slice(at.slice.cb.range()))
                .unwrap();
            assert_eq!(chroma.origin, (0, y / 16 * 8));
            assert_eq!(chroma.samples, [512; 64]);
        }
        for (y, row) in out.y.as_chunks::<16>().0.iter().copied().enumerate() {
            assert_eq!(row, [if y % 2 == 0 { top } else { bottom }; 16]);
        }
        assert_eq!(out.cb, vec![512; 8 * 17]);
    }
}

#[test]
fn alpha_accepts_only_visible_rows_or_a_complete_padded_slice() {
    let ctx = AlphaLayout::slice(Alpha::Sixteen, 1, 1).unwrap();
    // Modulo -1 + 0x4000, followed by a 16, 17 or 256-sample run.
    for (run, n) in [
        ("0 1111", 16),
        ("0 0000 00000010000", 17),
        ("0 0000 00011111111", 256),
    ] {
        let bytes = pack(&format!("1 0100000000000000 {run}"));
        let report = AlphaSamples::inspect_slice_with(&bytes, ctx);
        let v = AlphaSamples::decode_with_exact(&bytes[..], ctx);
        if n == 17 {
            assert!(v.is_err());
            assert!(report.parsed.is_err());
            assert!(!report.tree.diagnostics.is_empty());
            continue;
        }
        let raw = v.unwrap();
        assert_eq!(report.parsed.unwrap(), raw);
        assert_eq!(raw.samples, [0x3fff; 16]);
        cover(&report.tree, bytes.len() as u64 * 8);
    }
    let wrap = pack("1 00000000 1 0 011 0 1");
    let a =
        AlphaSamples::decode_with_exact(&wrap[..], AlphaLayout::exact(Alpha::Eight, 2).unwrap())
            .unwrap();
    assert_eq!(a.samples, [255, 3]);
}

#[test]
fn malformed_runs_never_extend_the_current_partition() {
    use wire_codec::NodeStatus;
    let layout = BlockLayout {
        blocks: 2,
        field: Field::Progressive,
    };
    // 2 DCs then 126 skipped ACs. No space remains for the non-zero level.
    let raw = pack("100000 1000 0000001111111 1 0");
    let report = Coefficients::inspect_slice_with(&raw, layout);
    let run = report.tree.find_by_path("data.ac[0].run").unwrap();
    assert_eq!(run.status, NodeStatus::Invalid);
    assert_eq!(run.span.start, BitPos::from_total_bits(0, 10));
    for result in [
        report.parsed,
        Coefficients::decode_with_exact(&raw[..], layout),
    ] {
        assert!(matches!(
            result,
            Err(ProResError::Invalid {
                field: "run",
                value: 126
            })
        ));
    }
    let mut raw = FLAT.to_vec();
    raw[44..46].fill(0);
    let err = decode(Bytes::from(raw), &mut || false).unwrap_err();
    assert!(matches!(err, ProResError::Partition { offset: 44, .. }));
    assert!(std::error::Error::source(&err).is_some());

    let bits = pack("00000 0 0000 11111111111");
    let a = AlphaLayout::exact(Alpha::Eight, 8).unwrap();
    let r = AlphaSamples::inspect_slice_with(&bits, a);
    assert!(r.parsed.is_err());
    assert!(AlphaSamples::decode_with_exact(&bits[..], a).is_err());
    let bad = r.tree.find_by_path("data.entry[0].long_run").unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span.start, BitPos::from_total_bits(0, 10));
}

#[test]
fn decoded_area_and_input_bounds_precede_plane_allocation() {
    let mut raw = FLAT.to_vec();
    raw[16..20].fill(255);
    assert!(matches!(
        decode(Bytes::from(raw), &mut || false),
        Err(ProResError::Limit {
            resource: "decoded pixels",
            ..
        })
    ));
    assert!(matches!(
        decode(Bytes::from(FLAT.repeat(2)), &mut || false),
        Err(ProResError::Wire(
            wire_codec::WireCodecError::TrailingBytes(50)
        ))
    ));
}

#[test]
fn segmented_component_lookahead_uses_only_the_last_four_bytes() {
    let mut input = std::collections::VecDeque::with_capacity(8);
    let raw = [0x82, 0x3e, 0, 0, 0];
    input.extend([0; 6]);
    input.extend(&raw[..2]);
    input.drain(..6);
    input.extend(&raw[2..]);
    assert!(!input.as_slices().1.is_empty());
    let ctx = BlockLayout {
        blocks: 4,
        field: Field::Progressive,
    };
    assert_eq!(
        Coefficients::decode_with_exact(input, ctx).unwrap(),
        Coefficients::decode_with_exact(&raw[..], ctx).unwrap()
    );
    for (n, raw) in [(0, &[0; 5][..]), (32, &[0; 6][..])] {
        assert!(Coefficients::decode_with_exact(raw, BlockLayout { blocks: n, ..ctx }).is_err());
    }
}

#[test]
fn a_body_only_record_decodes_from_physical_component_offsets() {
    use codec_prores::{Framing, decode::decode_with_framing};
    let full = decode(Bytes::from_static(FLAT), &mut || false).unwrap();
    let raw = Bytes::from_static(&FLAT[8..]);
    let body = decode_with_framing(raw.clone(), Framing::Body, &mut || false).unwrap();
    assert_eq!((body.y, body.cb, body.cr), (full.y, full.cb, full.cr));
    assert_eq!(body.frame.header, full.frame.header);
    assert_eq!(body.frame.pictures[0].slices[0].offset, 30);
    assert!(decode(raw, &mut || false).is_err());
}
