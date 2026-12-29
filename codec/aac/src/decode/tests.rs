mod adts;
mod coupling;
mod extensions;
mod routing;

use std::{collections::VecDeque, f64::consts::PI};

use wire_codec::{
    BitHit, BitPos, BitWrite, FieldRole, MsbBitWriter, NodeStatus, SyntaxValue, WireDecode,
    WireInspect,
};

use super::*;
use crate::raw_data_block::RawDataBlockUnit;

// Table 4.A.2, tuple index 67 (10000) is (+1, 0, 0, 0). A single
// long sine window, global gain 180, one band, no tools or deltas.
const SINGLE: &[u8] = &[0x01, 0x68, 0x00, 0x84, 0x21, 0x0e];

fn config(layout: u8, small: bool) -> LcConfig {
    let asc =
        AudioSpecificConfig::parse(&[0x11, 0x80 | layout << 3 | u8::from(small) << 2]).unwrap();
    LcConfig::try_from(&asc).unwrap()
}

fn put(b: &mut MsbBitWriter, width: u32, value: u64) {
    b.write_bits(width, value).unwrap();
}

fn finish(mut bits: MsbBitWriter) -> Bytes {
    put(&mut bits, 3, 7);
    bits.byte_align_zero();
    bits.into_bytes()
}

fn check_tree(tree: &SyntaxTree, len: usize) {
    check_tree_with_opaque(tree, len, 0);
}

fn check_tree_with_opaque(tree: &SyntaxTree, len: usize, opaque_ranges: usize) {
    let coverage = tree.coverage();
    assert_eq!(coverage.opaque_ranges, opaque_ranges);
    assert_eq!(coverage.omitted_ranges, 0);
    assert!(!coverage.budget_exhausted);
    assert_eq!(tree.is_partial(), opaque_ranges > 0);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    let mut next = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok);
        if node.role() == FieldRole::Computed {
            assert_eq!(node.span.wire_bits(), 0);
            continue;
        }
        if let Some(parent) = node.parent {
            let i = parent.0 as usize;
            let span = tree.nodes[i].span;
            assert_eq!(
                next[i].unwrap_or(span.start),
                node.span.start,
                "{}",
                tree.node_path(node.id)
            );
            assert!(node.span.end <= span.end);
            next[i] = Some(node.span.end);
        }
    }
    for (node, end) in tree.nodes.iter().zip(next) {
        if let Some(end) = end {
            assert_eq!(node.span.end, end, "{}", tree.node_path(node.id));
        }
    }
}

#[test]
fn scalefactor_codewords_match_the_canonical_book_and_reject_partial_prefixes() {
    use wire_codec::{InspectValues, ValueKey};

    for entry in books::ScalefactorCodebook::TABLE.entries() {
        let ValueKey::Exact(code) = entry.key else {
            panic!("expected a complete codeword")
        };
        let bits = (code as u32).max(1).ilog2() + 1;
        let (symbol, width) = books::BOOKS[0].lookup((code as u32) << (32 - bits));
        assert_eq!(width, bits);
        assert_eq!(entry.label.parse::<i16>().unwrap(), symbol as i16 - 60);
    }
    // Five one bits at the end of this packet cannot finish a scalefactor.
    let raw = Bytes::from_static(&[1, 0x68, 0, 0x84, 0x3f]);
    let report = RawDataBlock::inspect_bytes_with(raw, config(1, false));
    assert!(report.parsed.is_err());
    let short = report.tree.find_by_path("sfb[0].hcod_sf").unwrap();
    assert_eq!(short.status, NodeStatus::Truncated);
    assert!(short.value_info().is_none());
}

#[test]
fn contextual_expansion_uses_the_original_bytes_and_covers_each_field() {
    let bytes = Bytes::from_static(SINGLE);
    let preview = RawDataBlockUnit::inspect_bytes(bytes.clone());
    assert_eq!(
        preview.parsed.unwrap(),
        RawDataBlockUnit::decode_exact(bytes.clone()).unwrap()
    );
    let mut decoder = Decoder::new(config(1, false));
    let traced = decoder.decode_inspected(bytes.clone()).unwrap();
    let plain = Decoder::new(config(1, false))
        .decode(bytes.clone())
        .unwrap();
    assert_eq!(traced.pcm, plain.pcm);
    assert_eq!(traced.channels, plain.channels);
    assert_eq!(
        traced.pcm,
        Decoder::new(config(1, false)).decode_pcm(bytes).unwrap()
    );
    let channel = &plain.channels[0];
    assert_eq!(plain.first_element, "SCE");
    assert_eq!(channel.header_bits, 0..7);
    assert_eq!(channel.bits, 7..44);
    assert_eq!(channel.bands[0].scale_bits, 35..36);
    assert_eq!(channel.bands[0].bits, 39..44);
    assert_eq!(channel.bands[0].lines, 0..4);
    assert_eq!(&channel.quantized[..4], &[1, 0, 0, 0]);
    assert_eq!(channel.spectrum[0], 2f32.powi(20));
    assert_eq!(channel.bands[0].energy, 2f32.powi(40));
    assert!(plain.tree.is_none());
    let tree = traced.tree.unwrap();
    check_tree(&tree, SINGLE.len());
    check_tree(&preview.tree, SINGLE.len());
    let shallow = preview.tree.find_by_path("elements").unwrap();
    let deep = tree.find_by_path("elements").unwrap();
    assert!(RawDataBlockUnit::is_contextual(shallow));
    assert!(RawDataBlockUnit::is_contextual(deep));
    assert_eq!(shallow.span, deep.span);
    for (path, start, end, value) in [
        ("element[0].id_syn_ele", 0, 3, 0),
        ("individual_channel_stream[0].global_gain", 7, 15, 180),
        ("ics_info.max_sfb", 19, 25, 1),
        ("section[0].sect_cb", 26, 30, 1),
        ("sfb[0].hcod_sf", 35, 36, 0),
        ("window[0].tuple[0].codeword", 39, 44, 16),
        ("element[1].id_syn_ele", 44, 47, 7),
        ("byte_alignment", 47, 48, 0),
    ] {
        let field = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(field.span.start.to_wire_bits(), start, "{path}");
        assert_eq!(field.span.end.to_wire_bits(), end);
        assert_eq!(field.value, SyntaxValue::UInt(value));
        for i in start..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, i as usize)),
                BitHit::Node(field.id)
            );
        }
    }
    assert_eq!(
        tree.find_by_path("tuple[0].w").unwrap().value,
        SyntaxValue::Int(1)
    );
    // Semantic metadata, value tables, and computed field derivations.
    let id = tree.find_by_path("element[0].id_syn_ele").unwrap();
    assert_eq!(id.value_info().unwrap().label, "SCE");
    assert!(
        id.semantics()
            .refs()
            .any(|r| r.citation() == "ISO/IEC 14496-3 §4.4.2.1")
    );
    let section = tree.find_by_path("section[0].sect_cb").unwrap();
    let effective = tree
        .find_by_path("spectral_data.group[0].sfb[0].codebook")
        .unwrap();
    assert_eq!(section.value_info().unwrap().label, "HCB 1");
    assert_eq!(section.value_info(), effective.value_info());
    let scale = tree.find_by_path("sfb[0].hcod_sf").unwrap();
    assert_eq!(scale.value_info().unwrap().label, "0");
    let deltas = scale.desc.semantics.values.unwrap();
    assert_eq!(deltas.entries().len(), 121);
    // ISO/IEC 13818-7 Table A.1, raw codewords for indices 0, 59, 61 and 120.
    for (code, delta) in [(0x3ffe8, "-60"), (4, "-1"), (10, "+1"), (0x7fff3, "+60")] {
        assert_eq!(deltas.lookup(code).unwrap().label, delta);
    }
    assert!(deltas.lookup(1).is_none());
    let codeword = tree.find_by_path("tuple[0].codeword").unwrap();
    assert_eq!(
        codeword.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
    assert!(codeword.value_info().is_none());
    let win_seq = tree.find_by_path("ics_info.window_sequence").unwrap();
    assert_eq!(win_seq.value_info().unwrap().label, "ONLY_LONG");
    let win_shape = tree.find_by_path("ics_info.window_shape").unwrap();
    assert_eq!(win_shape.value_info().unwrap().label, "Sine");
    for (path, unit, expected_clause) in [
        (
            "section[0].sect_start",
            Some("bands"),
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "section[0].sect_end",
            Some("bands"),
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "scale_factor_data.group[0].sfb[0].scalefactor",
            None,
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "spectral_data.group[0].sfb[0].codebook",
            None,
            "ISO/IEC 14496-3 §4.6.3",
        ),
        ("tuple[0].w", None, "ISO/IEC 14496-3 §4.6.3"),
    ] {
        let computed = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(computed.role(), FieldRole::Computed, "{path}");
        assert!(computed.desc.semantics.summary.is_some(), "{path}");
        assert_eq!(computed.desc.unit, unit, "{path}");
        assert!(
            computed
                .semantics()
                .refs()
                .any(|r| r.citation() == expected_clause),
            "{path}"
        );
    }
    let first = tree.find_by_path("window[0].first_line").unwrap();
    assert_eq!(first.role(), FieldRole::Computed);
    assert_eq!(
        first.value,
        SyntaxValue::UInt(channel.bands[0].lines.start as u64)
    );
    assert_eq!(first.desc.unit, Some("lines"));
    assert_eq!(
        first.desc.semantics.citation_policy,
        wire_codec::CitationPolicy::Local
    );
    assert!(first.desc.semantics.summary.is_some());
    assert!(first.semantics().refs().next().is_none());
    let code = tree.find_by_path("tuple[0].codeword").unwrap();
    assert_eq!(&SINGLE[code.span.byte_range()], &[0x21, 0x0e]);
}

#[test]
fn malformed_fields_and_truncation_are_local_and_do_not_advance_history() {
    let cfg = config(1, false);
    let bytes = Bytes::from_static(SINGLE);
    let mut decoder = Decoder::new(cfg);
    let first = decoder.decode(bytes.clone()).unwrap();
    for len in 0..bytes.len() {
        let prefix = bytes.slice(..len);
        let plain = decoder.decode(prefix.clone()).unwrap_err();
        let report = RawDataBlock::inspect_bytes_with(prefix, cfg);
        assert!(matches!(
            plain,
            DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(!report.tree.diagnostics.is_empty());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated && n.span.end == BitPos::from_byte(len))
        );
        if len == 5 {
            let code = report.tree.find_by_path("tuple[0].codeword").unwrap();
            assert_eq!(code.status, NodeStatus::Truncated);
            assert_eq!(code.span.start, BitPos::new(4, 7));
            assert_eq!(
                report.tree.find_by_path("global_gain").unwrap().value,
                SyntaxValue::UInt(180)
            );
        }
    }
    for (bad, path, bit) in [
        (vec![1, 0x69, 0, 0x84, 0x21, 0x0e], "ics_reserved_bit", 15),
        (vec![1, 0x68, 0, 0xb0, 0x21, 0x0e], "sect_cb", 26),
        (vec![1, 0x68, 0, 0x84, 1, 0x0e], "sect_len_incr", 30),
        (vec![1, 0x68, 0, 0x84, 0x21, 0x0e, 1], "trailing_data", 48),
    ] {
        let report = RawDataBlock::inspect_bytes_with(bad.clone().into(), cfg);
        assert!(matches!(report.parsed, Err(DecodeError::Invalid { bit: at, .. }) if at == bit));
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid, "{path}");
        if path == "sect_cb" {
            assert_eq!(node.value, SyntaxValue::UInt(12));
            assert_eq!(
                node.value_info().unwrap().status,
                wire_codec::ValueStatus::Reserved
            );
        }
        assert_eq!(node.span.start.to_wire_bits(), bit as u64);
        assert_ne!(report.tree.diagnostics.len(), 0);
        assert!(
            matches!(decoder.decode_pcm(bad.into()), Err(DecodeError::Invalid { bit: at, .. }) if at == bit)
        );
    }
    assert!(matches!(
        decoder.decode(vec![0; 769].into()),
        Err(DecodeError::FrameSize {
            bytes: 769,
            limit: 768
        })
    ));
    let second = decoder.decode(bytes).unwrap();
    assert_eq!(
        second.channels[0].overlap,
        &first.channels[0].windowed[1024..]
    );
}

#[test]
fn segmented_input_keeps_the_same_prefix_codes_and_boundaries() {
    for i in 0..=SINGLE.len() {
        let mut queue = VecDeque::with_capacity(SINGLE.len());
        queue.resize(SINGLE.len() - i, 0u8);
        queue.extend(&SINGLE[..i]);
        queue.drain(..SINGLE.len() - i);
        queue.extend(&SINGLE[i..]);
        let mut cursor = ByteReader::new(queue);
        let decoded = RawDataBlock::decode_wire_with(&mut cursor, config(1, false)).unwrap();
        assert_eq!(cursor.remaining(), 0);
        assert_eq!(decoded.channels[0].bands[0].bits, 39..44);
        assert_eq!(decoded.channels[0].quantized[0], 1);
    }
}

#[test]
fn analytic_single_line_matches_both_long_transforms_and_overlap() {
    for small in [false, true] {
        let mut decoder = Decoder::new(config(1, small));
        let n = decoder.samples_per_frame();
        assert_eq!(n, if small { 960 } else { 1024 });
        let bytes = Bytes::from_static(SINGLE);
        let first = decoder.decode(bytes.clone()).unwrap();
        let second = decoder.decode_pcm(bytes.clone()).unwrap();
        let ch = &first.channels[0];
        for i in 0..2 * n {
            let angle = (i as f64 + 0.5) * PI / (2 * n) as f64;
            let transform = (angle + PI * 0.25).cos() * 32. / n as f64;
            let windowed = transform * angle.sin();
            assert!(
                (f64::from(ch.imdct[i]) - transform).abs() < 3e-9,
                "line {i}"
            );
            assert!((f64::from(ch.windowed[i]) - windowed).abs() < 5e-9);
            if i < n {
                assert_eq!(first.pcm[i], ch.windowed[i]);
                assert_eq!(second[i], ch.windowed[i] + ch.windowed[i + n]);
            }
        }
        decoder.reset();
        assert_eq!(decoder.decode_pcm(bytes).unwrap(), first.pcm);
    }
}

fn common_header(b: &mut MsbBitWriter, mask: u64) {
    put(b, 8, 0b0010_0101); // CPE, tag 2, common_window
    put(b, 11, 2); // one long-window band, no prediction
    put(b, 2, 1);
    put(b, 1, mask);
}

fn coded_channel(b: &mut MsbBitWriter, gain: u64, cb: u64) {
    put(b, 8, gain);
    put(b, 4, cb);
    put(b, 5, 1);
    if cb == 13 {
        put(b, 9, 256);
    } else {
        put(b, 1, 0);
    }
    put(b, 3, 0);
    if cb == 1 {
        put(b, 5, 16);
    }
}

fn pair(cb_left: u64, cb_right: u64, mask: u64) -> Bytes {
    let mut b = MsbBitWriter::new();
    common_header(&mut b, mask);
    coded_channel(&mut b, 180, cb_left);
    coded_channel(&mut b, 176, cb_right);
    finish(b)
}

#[test]
fn only_the_second_noise_band_uses_the_huffman_delta() {
    let mut b = MsbBitWriter::new();
    put(&mut b, 7, 0); // SCE, tag 0
    put(&mut b, 8, 180);
    put(&mut b, 11, 4); // two long-window bands, no prediction
    put(&mut b, 4, 13); // NOISE_HCB
    put(&mut b, 5, 2);
    put(&mut b, 9, 256); // first PNS band, zero PCM delta
    put(&mut b, 1, 0); // second PNS band, Huffman delta zero
    put(&mut b, 3, 0); // no pulse, TNS or gain control
    let bytes = finish(b);
    let plain = Decoder::new(config(1, false))
        .decode(bytes.clone())
        .unwrap();
    let traced = Decoder::new(config(1, false))
        .decode_inspected(bytes.clone())
        .unwrap();
    assert_eq!(plain.pcm, traced.pcm);
    assert_eq!(plain.channels, traced.channels);
    let tree = traced.tree.unwrap();
    check_tree(&tree, bytes.len());
    let first = tree.find_by_path("sfb[0].dpcm_noise_nrg").unwrap();
    let second = tree.find_by_path("sfb[1].hcod_noise_nrg").unwrap();
    assert_eq!(first.span.end, second.span.start);
    assert_eq!(second.span.wire_bits(), 1);
    assert_eq!(
        second.desc.key,
        "codec-aac/individual_channel@1.hcod_noise_nrg"
    );
    assert_eq!(second.value_info().unwrap().label, "0");
}

#[test]
fn same_stereo_mask_drives_three_distinct_reconstruction_tools() {
    for (left, right, expected) in [(1, 1, [1.5, 0.5]), (1, 14, [1., 1.]), (1, 15, [1., -1.])] {
        let bytes = pair(left, right, 1);
        let mut decoder = Decoder::new(config(2, false));
        let out = decoder.decode_inspected(bytes.clone()).unwrap();
        assert_eq!(out.first_element, "CPE");
        check_tree(out.tree.as_ref().unwrap(), bytes.len());
        let ms_used = out
            .tree
            .unwrap()
            .find_by_path("ms_mask[0].ms_used")
            .unwrap()
            .clone();
        assert_eq!(ms_used.span.start.to_wire_bits(), 21);
        assert_eq!(ms_used.value, SyntaxValue::Bool(true));
        for (i, ch) in out.channels.iter().enumerate() {
            assert_eq!(ch.tag, 2);
            assert!(ch.common_window);
            assert_eq!(ch.header_bits, 0..22);
            assert_eq!(ch.bands[0].mid_side, right == 1);
            assert_eq!(ch.bands[0].intensity, i == 1 && right >= 14);
            assert_eq!(ch.spectrum[0], 2f32.powi(20) * expected[i]);
        }
        assert_eq!(out.channels[0].bits.end, out.channels[1].bits.start);
    }
    let mut decoder = Decoder::new(config(2, false));
    let bytes = pair(13, 13, 1);
    let mut expected = Vec::new();
    for _ in 0..6 {
        let out = decoder.decode(bytes.clone()).unwrap();
        let l = &out.channels[0];
        let r = &out.channels[1];
        assert!(l.bands[0].noise && !l.bands[0].mid_side);
        assert!((l.bands[0].energy / 2f32.powi(45) - 1.).abs() < 1e-5);
        assert!(
            l.spectrum
                .iter()
                .zip(&r.spectrum)
                .all(|(&x, &y)| x == 2. * y)
        );
        expected.push(out.pcm);
    }
    assert_ne!(expected[1], expected[2]);
    let mut seek = Decoder::new(config(2, false));
    seek.set_frame_index(4);
    seek.decode_pcm(bytes.clone()).unwrap();
    assert_eq!(seek.decode_pcm(bytes).unwrap(), expected[5]);
}

#[test]
fn escape_signs_precede_both_magnitudes_and_pulses_correct_nonzero_lines() {
    let mut b = MsbBitWriter::new();
    put(&mut b, 7, 0);
    put(&mut b, 8, 100);
    put(&mut b, 11, 2);
    put(&mut b, 4, 11);
    put(&mut b, 5, 1);
    put(&mut b, 1, 0);
    put(&mut b, 1, 1);
    put(&mut b, 8, 0); // one pulse, start at SFB 0
    put(&mut b, 5, 0);
    put(&mut b, 4, 1);
    put(&mut b, 2, 0);
    put(&mut b, 5, 4); // book 11, index 288 (16, 16)
    put(&mut b, 2, 2); // minus, plus
    put(&mut b, 5, 0); // escape 16
    put(&mut b, 7, 0b1000001); // escape 33
    put(&mut b, 4, 0); // second pair (0, 0)
    let bytes = finish(b);
    let out = Decoder::new(config(1, false))
        .decode_inspected(bytes.clone())
        .unwrap();
    let ch = &out.channels[0];
    assert_eq!(&ch.quantized[..4], &[-17, 33, 0, 0]);
    assert_eq!(ch.pulses, 1);
    assert_eq!(ch.bands[0].bits.len(), 23);
    let tree = out.tree.unwrap();
    check_tree(&tree, bytes.len());
    assert_eq!(
        tree.find_by_path("escape[1].escape_word")
            .unwrap()
            .span
            .wire_bits(),
        5
    );
    assert_eq!(
        tree.find_by_path("tuple[0].y").unwrap().value,
        SyntaxValue::Int(-16)
    );
}

// Two complete ADTS frames from a generated 750 Hz mono sine. Encoded
// at 48 kHz/32 kb/s with FFmpeg's AAC two-loop encoder, PNS disabled.
// The priming frame was removed before decoding the independent f32le
// reference. The selected packets exercise TNS, grouping and long-stop.
#[test]
fn real_short_blocks_and_long_stop_match_reference_pcm() {
    use crate::adts::AdtsFrame;
    let mut adts = &[
        0xff, 0xf1, 0x4c, 0x40, 0x0d, 0xdf, 0xfc, 0x01, 0x62, 0x95, 0xdc, 0x7b, 0xb2, 0xf4, 0x61,
        0xff, 0xf4, 0x5f, 0xad, 0x3e, 0xbd, 0xe7, 0xfa, 0xff, 0xe9, 0xff, 0xff, 0x74, 0x9d, 0xf1,
        0xbc, 0x14, 0xa5, 0x29, 0x18, 0xc6, 0x21, 0x18, 0xc6, 0x32, 0x94, 0xa5, 0x04, 0x10, 0x40,
        0xa2, 0x8a, 0x29, 0x14, 0x51, 0x44, 0x91, 0x22, 0x44, 0x92, 0x4a, 0x49, 0x49, 0x29, 0x24,
        0x1c, 0x73, 0x88, 0x07, 0x1c, 0xe2, 0x01, 0xc7, 0x38, 0x80, 0x71, 0xce, 0x21, 0xed, 0xbd,
        0xb7, 0xb6, 0xf6, 0xca, 0x52, 0x95, 0x29, 0x4a, 0x4e, 0x97, 0x4b, 0xa5, 0xd3, 0xb0, 0xad,
        0x85, 0x6c, 0x2b, 0x61, 0x4a, 0x28, 0xa2, 0x91, 0x45, 0x14, 0x49, 0x12, 0x24, 0x49, 0x24,
        0xa4, 0x94, 0x92, 0x92, 0x5c, 0xff, 0xf1, 0x4c, 0x40, 0x0e, 0x5f, 0xfc, 0x01, 0x26, 0xf1,
        0x88, 0x90, 0x82, 0x48, 0xb9, 0x4f, 0x55, 0x55, 0xfc, 0x77, 0xfc, 0xfd, 0x6a, 0x4e, 0x9c,
        0x2e, 0xed, 0x35, 0x77, 0x2b, 0xa9, 0xaf, 0xb7, 0xdf, 0xf6, 0xfd, 0x5a, 0x48, 0x0a, 0x36,
        0xc2, 0x00, 0x9d, 0xf7, 0x3e, 0x41, 0x34, 0xd3, 0x4d, 0x34, 0xae, 0x44, 0x77, 0x08, 0x55,
        0x53, 0x9a, 0x69, 0xa1, 0x09, 0xd9, 0xfd, 0xfd, 0xc3, 0xff, 0x1f, 0x01, 0xdf, 0x7f, 0x72,
        0x1f, 0x1f, 0x00, 0x7b, 0xfb, 0x90, 0xf8, 0xfe, 0x24, 0xb7, 0x0f, 0xe2, 0x65, 0xf1, 0x41,
        0xe4, 0xfe, 0x26, 0x4f, 0x31, 0x8b, 0xf8, 0x99, 0x7c, 0x40, 0x52, 0xf0, 0x79, 0x3f, 0x8c,
        0x59, 0x7f, 0x84, 0x18, 0xbf, 0x88, 0x00, 0x01, 0x2c, 0xc0, 0x00, 0x4b, 0x30, 0x0e,
    ][..];
    let mut decoder = Decoder::new(config(1, false));
    let mut filters = 0;
    for (sequence, power, samples) in [
        (
            WindowSequence::EightShort,
            11.713918669,
            [
                0.,
                -0.0846425,
                0.19792855,
                -0.2039204,
                0.12524267,
                -0.053642433,
            ],
        ),
        (
            WindowSequence::LongStop,
            8.191862012,
            [
                0.12072505,
                -0.059056297,
                0.110978074,
                -0.12823656,
                0.08506337,
                -0.05667042,
            ],
        ),
    ] {
        let header = AdtsFrame::parse(adts).unwrap().header;
        let payload = &adts[header.payload_offset()..header.aac_frame_length];
        let result = decoder
            .decode_inspected(Bytes::copy_from_slice(payload))
            .unwrap();
        let channel = &result.channels[0];
        assert_eq!(channel.window_sequence, sequence);
        assert_eq!(
            channel.window_groups.iter().sum::<u8>(),
            if sequence == WindowSequence::EightShort {
                8
            } else {
                1
            }
        );
        filters += channel.tns_filters.len();
        for filter in &channel.tns_filters {
            assert!(!filter.bits.is_empty());
            assert!(filter.lines.end <= channel.spectrum.len());
        }
        check_tree(&result.tree.unwrap(), payload.len());
        for (i, sample) in [143, 507, 588, 690, 921, 1019].into_iter().zip(samples) {
            assert!(
                (result.pcm[i] - sample).abs() < 5e-7,
                "{sequence:?}, sample {i}"
            );
        }
        let sum: f64 = result.pcm.iter().map(|&v| f64::from(v).powi(2)).sum();
        assert!((sum - power).abs() < 0.00001);
        adts = &adts[header.aac_frame_length..];
    }
    assert!(adts.is_empty());
    assert_eq!(filters, 2);
}

#[test]
fn every_short_transform_matches_a_cosine_in_its_own_time_interval() {
    for small in [false, true] {
        let mut b = MsbBitWriter::new();
        put(&mut b, 7, 0);
        put(&mut b, 8, 180);
        put(&mut b, 4, 0b0100);
        put(&mut b, 4, 1);
        put(&mut b, 7, 0x7f);
        put(&mut b, 4, 1);
        put(&mut b, 3, 1);
        put(&mut b, 4, 0);
        for i in 0..8 {
            put(&mut b, 5, 16 + (i % 2));
        }
        let mut decoder = Decoder::new(config(1, small));
        let out = decoder.decode(finish(b)).unwrap();
        let n = decoder.samples_per_frame() / 8;
        let ch = &out.channels[0];
        assert_eq!(ch.window_groups, [8]);
        assert_eq!(ch.bands.len(), 8);
        let pad = (7 * n) / 2;
        assert!(ch.windowed[..pad].iter().all(|v| *v == 0.));
        for i in 0..8 {
            assert_eq!(ch.bands[i].window as usize, i);
            assert_eq!(ch.bands[i].lines, i * n..i * n + 4);
            let amplitude = if i % 2 == 0 { 32. } else { -32. };
            for j in 0..(2 * n) {
                let angle = (j as f64 + 0.5) * PI / (2 * n) as f64;
                let expected = (angle + PI * 0.25).cos() * amplitude / n as f64;
                assert!((f64::from(ch.imdct[2 * n * i + j]) - expected).abs() < 2e-8);
            }
        }
    }
}

#[test]
fn an_excerpt_can_select_the_missing_left_window_without_altering_subsequent_blocks() {
    let mut block = SINGLE.to_vec();
    block[2] |= 0x20;
    let bytes = Bytes::from(block);
    let mut standard = Decoder::new(config(1, false));
    let mut capture = Decoder::new(config(1, false)).with_initial_window_shape(WindowShape::Sine);
    let first = standard.decode_pcm(bytes.clone()).unwrap();
    let other = capture.decode_pcm(bytes.clone()).unwrap();
    assert_ne!(first, other);
    assert_eq!(
        standard.decode_pcm(bytes.clone()).unwrap(),
        capture.decode_pcm(bytes.clone()).unwrap()
    );
    capture.reset();
    assert_eq!(capture.decode_pcm(bytes).unwrap(), other);
}
