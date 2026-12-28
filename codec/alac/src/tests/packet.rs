#[cfg(feature = "decode")]
mod pcm;

use std::{collections::VecDeque, ops::Range};

use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteReader, ByteWriter, FieldRole, InspectOptions, MsbBitWriter,
    NodeStatus, SyntaxTree, SyntaxValue, TableSelection, WireCodecError, WireDecode,
    WireDecodeWith, WireEncode, WireInspectWith,
};
use yams_diagnostics::find_source;

use crate::{AlacError, AudioData, AudioElement, ElementBody, ElementKind, Packet, SpecificConfig};

// Independent FFmpeg vectors. 4096 mono s16le zeros and the final one-sample
// s24le stereo packet of a 4097-sample ramp encoded at compression_level 0.
const QUIET: &[u8] = &[
    0, 0, 0, 0, 0, 0x0f, 0x08, 1, 0, 0, 0, 0, 0, 0, 0, 0xff, 0x87, 0xff, 0xf0,
];
const SHORT: &[u8] = &[
    0x20, 0, 0x12, 0, 0, 0, 3, 0x7d, 0x17, 0x63, 0x7d, 0x8e, 0xc5, 0xc0,
];

fn config(depth: u8, channels: u8, samples: u32) -> SpecificConfig {
    let mut raw = *super::SIX;
    raw[..4].copy_from_slice(&samples.to_be_bytes());
    raw[5] = depth;
    raw[9] = channels;
    raw[12..20].fill(0);
    raw[20..].copy_from_slice(&48_000_u32.to_be_bytes());
    SpecificConfig::decode_exact(raw.as_slice()).unwrap()
}

fn audio(packet: &Packet, index: usize) -> &AudioElement {
    let ElementBody::Audio(a) = packet.elements()[index].body() else {
        panic!("expected audio")
    };
    a
}

fn assert_field(tree: &SyntaxTree, path: &str, bits: Range<usize>, value: SyntaxValue) {
    let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
    assert_eq!(
        node.span.start,
        BitPos::from_total_bits(0, bits.start),
        "{path}"
    );
    assert_eq!(
        node.span.end,
        BitPos::from_total_bits(0, bits.end),
        "{path}"
    );
    assert_eq!(node.span.effective_bits as usize, bits.len());
    assert_eq!(node.value, value);
    for i in bits {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, i)),
            BitHit::Node(node.id)
        );
    }
}

fn check(cfg: &SpecificConfig, input: &[u8]) -> (Packet, SyntaxTree) {
    let bytes = Bytes::copy_from_slice(input);
    let report = Packet::inspect_bytes_with(bytes.clone(), cfg);
    let packet = report.parsed.unwrap();
    assert_eq!(packet, Packet::decode_with_exact(input, cfg).unwrap());
    let tree = report.tree;
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..input.len());
    assert!(tree.diagnostics.is_empty());
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut next = parent.span.start;
        let mut has_children = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            if child.role() == FieldRole::Computed {
                assert_eq!(child.span.effective_bits, 0);
                continue;
            }
            assert_eq!(child.span.start, next, "{}", tree.node_path(child.id));
            assert!(child.span.end <= parent.span.end);
            next = child.span.end;
            has_children = true;
        }
        if has_children {
            assert_eq!(next, parent.span.end, "{}", tree.node_path(parent.id));
        }
    }
    let mut out = BytesMut::from(&[0x55][..]);
    packet.encode(&mut ByteWriter::new(&mut out)).unwrap();
    assert_eq!(out[0], 0x55);
    assert_eq!(&out[1..], input);
    for split in 0..=input.len() {
        let mut buf = VecDeque::with_capacity(input.len());
        for &byte in input[..split].iter().rev() {
            buf.push_front(byte);
        }
        buf.extend(&input[split..]);
        assert_eq!(Packet::decode_with_exact(buf, cfg).unwrap(), packet);
    }
    for cut in 0..bytes.len() {
        let mut c = ByteReader::new(bytes.slice(..cut));
        let plain = Packet::decode_with(&mut c, cfg).unwrap_err();
        let (r, rest) = Packet::inspect_prefix_with(bytes.slice(..cut), cfg);
        assert_eq!(c.into_inner(), rest);
        assert!(
            matches!(
                find_source::<WireCodecError>(&plain),
                Some(WireCodecError::UnexpectedEof { .. })
            ),
            "cut {cut}: {plain:?}"
        );
        assert_eq!(plain.to_string(), r.parsed.unwrap_err().to_string());
        let d = &r.tree.diagnostics[0];
        let n = r.tree.get(d.node_id).unwrap();
        assert_eq!(n.status, NodeStatus::Truncated, "{cut}");
        assert_eq!(d.span.end, BitPos::from_byte(cut));
        assert_eq!(d.span, n.span);
    }
    let extra = Bytes::from([input, &[1, 2]].concat());
    for r in [
        Packet::decode_with_exact(extra.clone(), cfg),
        Packet::inspect_bytes_with(extra, cfg).parsed,
    ] {
        assert!(matches!(
            find_source::<WireCodecError>(&r.unwrap_err()),
            Some(WireCodecError::TrailingBytes(2))
        ));
    }
    (packet, tree)
}

#[test]
fn verbatim_pair_uses_the_declared_full_precision_and_explicit_count() {
    let mut cfg = config(24, 2, 4096);
    cfg.kb = 0; // Verbatim packets have no Rice parameters.
    let (packet, tree) = check(&cfg, SHORT);
    assert_eq!(packet.samples_per_channel(), 1);
    let first = &packet.elements()[0];
    assert_eq!(first.kind(), ElementKind::Pair);
    assert_eq!(first.bit_range(), 0..103);
    let a = audio(&packet, 0);
    assert_eq!(a.explicit_count().unwrap().get(), 1);
    let AudioData::Verbatim(v) = a.data() else {
        panic!()
    };
    assert_eq!(v.start_bit(), 55);
    assert_eq!(v.values(), &[-4_289_615, -4_274_334]);
    assert_field(
        &tree,
        "encoded.body.elements[0].body.explicit_count",
        23..55,
        SyntaxValue::UInt(1),
    );
    assert_field(
        &tree,
        "encoded.body.elements[0].body.data.sample[1].values",
        79..103,
        SyntaxValue::Int(-4_274_334),
    );
    assert_eq!(packet.elements()[1].kind(), ElementKind::End);
    assert!(!format!("{packet:?}").contains("4289615"));
}

#[test]
fn compressed_silence_retains_one_escape_run_for_all_remaining_samples() {
    let cfg = config(16, 1, 4096);
    let (packet, tree) = check(&cfg, QUIET);
    let AudioData::Compressed(c) = audio(&packet, 0).data() else {
        panic!()
    };
    assert_eq!(c.predictors()[0].coefficients(), &[128, 0, 0, 0]);
    assert_eq!(c.channel_mix(), crate::ChannelMix::Independent);
    assert_eq!(c.predictors()[0].bit_range(), 39..119);
    let stream = &c.residuals()[0];
    assert_eq!(stream.errors().count(), 4096);
    assert!(stream.errors().all(|n| n == 0));
    let [entry] = stream.entries() else { panic!() };
    assert_eq!(entry.code_bits(), 119..120);
    assert_eq!(entry.run_bits(), Some(120..145));
    assert_eq!(entry.zero_run().unwrap().unsigned(), 4095);
    let base = "encoded.body.elements[0].body.data.residuals[0].sample[0]";
    assert_field(
        &tree,
        &format!("{base}.code.prefix"),
        119..120,
        SyntaxValue::UInt(0),
    );
    assert_field(
        &tree,
        &format!("{base}.zero_run.prefix"),
        120..129,
        SyntaxValue::UInt(9),
    );
    assert_field(
        &tree,
        &format!("{base}.zero_run.suffix"),
        129..145,
        SyntaxValue::UInt(4095),
    );
    assert_field(
        &tree,
        "encoded.body.elements[1].kind",
        145..148,
        SyntaxValue::UInt(7),
    );
}

fn append(b: &mut MsbBitWriter, parts: &[(u32, u64)]) {
    for &(width, v) in parts {
        b.write_bits(width, v).unwrap();
    }
}

fn mixed_pair() -> Bytes {
    let mut b = MsbBitWriter::new();
    // A 24-bit pair with eight low bits, mode zero and no FIR coefficients.
    append(
        &mut b,
        &[
            (3, 1),
            (4, 3),
            (12, 0),
            (4, 2),
            (8, 1),
            (8, 1),
            (16, 0x0780),
            (16, 0x0780),
        ],
    );
    b.write_bytes(&[7, 8, 9, 10, 11, 12, 13, 14]).unwrap();
    // U = [0,0,-1,2]. The first run has length one. An empty run after
    // -1 also applies a one-unit bias to the next folded value.
    append(&mut b, &[(1, 0), (5, 2), (1, 0), (2, 0), (4, 0b1110)]);
    // V = [0,0,0,0], one run of length three.
    append(&mut b, &[(1, 0), (5, 4), (3, 7)]);
    b.into_bytes()
}

#[test]
fn low_plane_is_interleaved_but_residual_history_restarts_per_channel() {
    let (packet, tree) = check(&config(24, 2, 4), &mixed_pair());
    let a = audio(&packet, 0);
    assert_eq!(a.tag(), 3);
    assert_eq!(a.shifted_bytes().bits(), 8);
    let AudioData::Compressed(c) = a.data() else {
        panic!()
    };
    assert_eq!((c.mix_shift(), c.mix_weight(), c.precision()), (1, 1, 17));
    assert_eq!(c.low_start_bit(), 71);
    assert_eq!(c.channel_mix(), crate::ChannelMix::WeightedDifference);
    for (i, predictor) in c.predictors().iter().enumerate() {
        let path = format!("encoded.body.elements[0].body.data.predictors[{i}]");
        let span = tree.find_by_path(&path).unwrap().span;
        let bits = predictor.bit_range();
        assert_eq!(bits, 39 + i as u32 * 16..55 + i as u32 * 16);
        assert_eq!(span.wire_bits(), u64::from(bits.end - bits.start));
    }
    assert_eq!(c.low_bits(), &[7, 8, 9, 10, 11, 12, 13, 14]);
    assert_eq!(c.residuals()[0].errors().collect::<Vec<_>>(), [0, 0, -1, 2]);
    assert_eq!(c.residuals()[1].errors().collect::<Vec<_>>(), [0, 0, 0, 0]);
    assert_field(
        &tree,
        "encoded.body.elements[0].body.data.low[7].low_bits",
        127..135,
        SyntaxValue::UInt(14),
    );
    let entries = c.residuals()[0].entries();
    assert_eq!(entries[0].run_bits(), Some(136..141));
    assert_eq!(entries[1].zero_run().unwrap().unsigned(), 0);
    assert_eq!(entries[2].code_bits(), 144..148);
    assert_field(
        &tree,
        "encoded.body.elements[0].body.data.residuals[0].sample[3].code.prefix",
        144..148,
        SyntaxValue::UInt(3),
    );
}

#[test]
fn ancillary_lengths_alignment_and_multichannel_headers_stay_inside_the_packet() {
    let mut b = MsbBitWriter::new();
    append(&mut b, &[(3, 6), (4, 15), (8, 0)]); // Extended fill, 15 + 0 - 1 bytes
    b.write_bytes(&[0x55; 14]).unwrap();
    append(&mut b, &[(3, 4), (4, 3), (1, 1), (8, 255), (8, 0)]);
    b.byte_align_zero();
    b.write_bytes(&[0x33; 255]).unwrap();
    for (kind, sample) in [(0, 17), (3, 18)] {
        append(&mut b, &[(3, kind), (4, 3), (12, 0), (4, 1), (16, sample)]);
    }
    append(&mut b, &[(3, 7)]);
    let mut cfg = config(16, 2, 1);
    cfg.max_frame_bytes = 16.try_into().ok();
    let (packet, tree) = check(&cfg, &b.into_bytes());
    assert!(packet.exceeds_max_frame_bytes());
    assert_eq!(
        tree.find_by_path("exceeds_max_frame_bytes").unwrap().value,
        SyntaxValue::Bool(true)
    );
    let elements = packet.elements();
    let ElementBody::Fill(fill) = elements[0].body() else {
        panic!()
    };
    assert_eq!(fill.payload, 15..127);
    let ElementBody::Data(stream) = elements[1].body() else {
        panic!()
    };
    assert_eq!(stream.payload, 152..2192);
    assert!(stream.byte_aligned);
    assert_eq!(stream.tag, 3);
    assert_eq!(elements[2].bit_range(), 2192..2231);
    assert_eq!(elements[3].kind(), ElementKind::LowFrequency);
    assert_field(
        &tree,
        "encoded.body.elements[3].body.data.sample[0].values",
        2254..2270,
        SyntaxValue::Int(18),
    );
}

fn invalid(cfg: &SpecificConfig, input: &[u8], path: &str) -> AlacError {
    let mut cursor = ByteReader::new(Bytes::copy_from_slice(input));
    let err = Packet::decode_with(&mut cursor, cfg).unwrap_err();
    let (report, rest) = Packet::inspect_prefix_with(Bytes::copy_from_slice(input), cfg);
    assert_eq!(cursor.into_inner(), rest);
    assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
    let n = report
        .tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path} {err}"));
    assert_eq!(n.status, NodeStatus::Invalid, "{path}");
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == n.id && d.span == n.span),
        "{path}"
    );
    err
}

#[test]
fn impossible_low_planes_are_corrupt_but_a_wide_pair_is_a_decoder_limit() {
    let path = "encoded.body.elements[0].body.shifted_bytes";
    for (depth, mask) in [(16, 0x08), (8, 0x04), (8, 0x08)] {
        let mut bytes = QUIET.to_vec();
        bytes[2] ^= mask;
        let err = invalid(&config(depth, 1, 4096), &bytes, path);
        assert!(
            matches!(err, AlacError::InvalidLowPlane {depth:d,shift} if d == depth && shift >= d)
        );
        assert!(!err.is_unsupported(), "{err}");
    }
    let mut pair = QUIET.to_vec();
    pair[0] |= 0x20;
    let err = invalid(&config(32, 2, 4096), &pair, path);
    assert!(matches!(
        err,
        AlacError::ResidualWidth {
            depth: 32,
            shift: 0,
            channels: 2
        }
    ));
    assert!(err.is_unsupported());
}

#[test]
fn invalid_headers_and_run_lengths_pin_the_original_fields() {
    let cfg = config(16, 1, 4096);
    for (offset, mask, path) in [
        (0, 1, "reserved"),
        (2, 12, "shifted_bytes"),
        (5, 0x20, "data.predictors[0].mode"),
        (5, 0x0e, "data.predictors[0].quantization"),
        (16, 0x08, "data.residuals[0].sample[0].zero_run.suffix"),
    ] {
        let mut v = QUIET.to_vec();
        v[offset] ^= mask;
        invalid(&cfg, &v, &format!("encoded.body.elements[0].body.{path}"));
    }
    let mut short = SHORT.to_vec();
    short[6] &= !2;
    assert!(matches!(
        invalid(
            &config(24, 2, 4096),
            &short,
            "encoded.body.elements[0].body.explicit_count"
        ),
        AlacError::PacketLength { samples: 0, .. }
    ));
    assert!(matches!(
        invalid(&cfg, SHORT, "encoded.body.elements[0].kind"),
        AlacError::PacketChannels {
            expected: 1,
            actual: 2
        }
    ));
    for id in [2, 5] {
        assert!(matches!(
            invalid(&cfg, &[id << 5], "encoded.body.elements[0].kind"),
            AlacError::UnsupportedElement(_)
        ));
    }
    assert!(matches!(
        invalid(&cfg, &[0xe0], "encoded.body.elements[0].kind"),
        AlacError::PacketChannels { actual: 0, .. }
    ));
    let mut b = MsbBitWriter::new();
    append(
        &mut b,
        &[
            (3, 0),
            (4, 0),
            (12, 0),
            (4, 9),
            (32, 1),
            (16, 0),
            (3, 0),
            (4, 1),
            (12, 0),
            (4, 1),
        ],
    );
    assert!(matches!(
        invalid(
            &config(16, 2, 2),
            &b.into_bytes(),
            "encoded.body.elements[1].body.partial"
        ),
        AlacError::SampleMismatch {
            expected: 1,
            actual: 2
        }
    ));
}

#[test]
fn packet_limits_precede_sample_storage_and_do_not_restrict_cookie_inspection() {
    assert!(
        config(16, 9, 4096)
            .check_packet_channels()
            .unwrap_err()
            .is_unsupported()
    );
    assert!(!AlacError::MixShift(32).is_unsupported());
    assert!(matches!(
        Packet::decode_with_exact(QUIET, &config(16, 9, 4096)),
        Err(AlacError::PacketChannelLimit(9))
    ));
    assert!(matches!(
        invalid(
            &config(16, 1, u32::MAX),
            &QUIET[..3],
            "encoded.body.elements[0].body.partial"
        ),
        AlacError::PacketSampleLimit(u32::MAX)
    ));
    let mut cfg = config(16, 1, 4096);
    cfg.kb = 0;
    assert!(matches!(
        invalid(&cfg, QUIET, "encoded.body.elements[0].body.escape"),
        AlacError::RiceLimit
    ));
    let mut b = MsbBitWriter::new();
    for _ in 0..256 {
        append(&mut b, &[(3, 6), (4, 0)]);
    }
    let bytes = b.into_bytes();
    for r in [
        Packet::decode_with_exact(bytes.clone(), &cfg),
        Packet::inspect_bytes_with(bytes, &cfg).parsed,
    ] {
        assert!(matches!(r, Err(AlacError::ElementLimit)));
    }
}

#[test]
fn extreme_residuals_preserve_the_escape_width_and_reject_post_run_overflow() {
    let mut cfg = config(32, 1, 2);
    cfg.mb = 0;
    let mut b = MsbBitWriter::new();
    // Zero history selects k=8. The following length-zero run adds one
    // to the next folded residual, which must remain representable.
    append(
        &mut b,
        &[
            (23, 0),
            (16, 0),
            (16, 0x0780),
            (1, 0),
            (8, 0),
            (9, 511),
            (32, u32::MAX.into()),
            (3, 7),
        ],
    );
    assert!(matches!(
        invalid(
            &cfg,
            &b.into_bytes(),
            "encoded.body.elements[0].body.data.residuals[0].sample[1].code.suffix"
        ),
        AlacError::ResidualOverflow
    ));
    let mut b = MsbBitWriter::new();
    append(
        &mut b,
        &[
            (23, 0),
            (16, 0),
            (16, 0x0780),
            (9, 511),
            (32, u32::MAX.into()),
            (7, 0),
            (3, 7),
        ],
    );
    let (packet, _) = check(&cfg, &b.into_bytes());
    let AudioData::Compressed(c) = audio(&packet, 0).data() else {
        panic!()
    };
    assert_eq!(c.residuals()[0].errors().collect::<Vec<_>>(), [i32::MIN, 0]);
}

#[test]
fn full_precision_verbatim_pairs_have_no_residual_guard_bit() {
    let mut b = MsbBitWriter::new();
    append(
        &mut b,
        &[
            (3, 1),
            (4, 0),
            (12, 0),
            (4, 1),
            (32, 0x8000_0000),
            (32, 0x7fff_ffff),
            (3, 7),
        ],
    );
    let cfg = config(32, 2, 1);
    let bytes = b.into_bytes();
    let (packet, _) = check(&cfg, &bytes);
    let AudioData::Verbatim(v) = audio(&packet, 0).data() else {
        panic!()
    };
    assert_eq!(v.values(), [i32::MIN, i32::MAX]);
    let mut compressed = bytes.to_vec();
    compressed[2] &= !2;
    assert!(matches!(
        invalid(
            &cfg,
            &compressed,
            "encoded.body.elements[0].body.shifted_bytes"
        ),
        AlacError::ResidualWidth {
            depth: 32,
            shift: 0,
            channels: 2
        }
    ));
}

#[test]
fn a_folded_adaptive_stream_replays_the_last_word_and_its_truncation() {
    let mut cfg = config(24, 1, 1025);
    cfg.pb = 0;
    let mut b = MsbBitWriter::new();
    // The first escape saturates history. Subsequent words use k=7
    // instead of the k=1 selected by the initial cookie.
    append(
        &mut b,
        &[(23, 0), (16, 0), (16, 0x0780), (9, 511), (24, 65_536)],
    );
    for _ in 1..1024 {
        append(&mut b, &[(7, 0)]);
    }
    append(&mut b, &[(8, 2), (3, 7)]);
    let bytes = b.into_bytes();
    let plain = Packet::decode_with_exact(bytes.clone(), &cfg).unwrap();
    let options = InspectOptions::default().with_table_inline_limit(2);
    let path = "encoded.body.elements[0].body.data.residuals[0].sample[1024].code.suffix";
    let folded = Packet::inspect_bytes_with_options(bytes.clone(), &cfg, options.clone());
    assert_eq!(folded.parsed.unwrap(), plain);
    assert!(folded.tree.find_by_path(path).is_none());
    let focus = TableSelection::containing_byte(907, 2);
    let full = Packet::inspect_bytes_with_options(
        bytes.clone(),
        &cfg,
        options.clone().with_table_selection(focus),
    );
    assert_eq!(full.parsed.unwrap(), plain);
    assert_field(&full.tree, path, 7250..7257, SyntaxValue::UInt(1));
    let short = bytes.slice(..907);
    let err = Packet::decode_with_exact(short.clone(), &cfg).unwrap_err();
    let traced = Packet::inspect_bytes_with_options(short, &cfg, options);
    assert_eq!(err.to_string(), traced.parsed.unwrap_err().to_string());
    let failed = traced.tree.find_by_path(path).unwrap();
    assert_eq!(failed.status, NodeStatus::Truncated);
    assert_eq!(failed.span.start, BitPos::new(906, 2));
    assert_eq!(failed.span.end, BitPos::from_byte(907));
}
