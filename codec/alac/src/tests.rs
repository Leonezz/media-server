mod packet;

use std::{collections::VecDeque, fmt::Debug};

use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, ByteReader, ByteWriter, FieldRole, NodeStatus, RefRole, SyntaxTree,
    SyntaxValue, WireCodecError, WireDecode, WireEncode, WireInspect,
};
use yams_diagnostics::{Diagnostic, find_source};

use crate::{
    AlacError, ChannelLayoutInfo, ChannelLayoutTag, CompatibleVersion, MagicCookie, SpecificConfig,
};

// FFmpeg -f s24le -ar 96000 -ac 6 -i - -c:a alac -fflags +bitexact
// -flags:a +bitexact out.m4a, 4177 silent samples per channel. The sound
// entry's 16.16 rate is 48000 Hz, the inner configuration carries 96000 Hz.
const SIX: &[u8; 24] = &[
    0, 0, 16, 0, 0, 24, 40, 10, 14, 6, 0, 0, 0, 1, 32, 4, 0, 210, 240, 0, 0, 1, 119, 0,
];

// ALACMagicCookieDescription.txt, ALACChannelLayoutInfo, MPEG 5.1 D.
const LAYOUT: &[u8; 24] = &[
    0, 0, 0, 24, b'c', b'h', b'a', b'n', 0, 0, 0, 0, 0, 124, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0,
];

fn record<T>(bytes: &[u8]) -> (T, SyntaxTree)
where
    T: Debug
        + PartialEq
        + WireDecode<Error = AlacError>
        + WireInspect<Error = AlacError>
        + WireEncode<Error = AlacError>,
{
    let input = Bytes::copy_from_slice(bytes);
    let report = T::inspect_bytes(input.clone());
    let value = report.parsed.unwrap();
    assert_eq!(T::decode_exact(input.clone()).unwrap(), value);
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty());
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..bytes.len());
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut pos = parent.span.start;
        let mut children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id))
            .peekable();
        if children.peek().is_some() {
            for n in children {
                assert_eq!(n.span.start, pos);
                assert!(n.span.end <= parent.span.end);
                assert_eq!(
                    n.span.effective_bits,
                    (n.span.byte_range().len() * 8) as u32
                );
                pos = n.span.end;
            }
            assert_eq!(pos, parent.span.end);
        }
    }
    let mut output = BytesMut::from(&[0xa5][..]);
    value.encode(&mut ByteWriter::new(&mut output)).unwrap();
    assert_eq!(output[0], 0xa5);
    assert_eq!(&output[1..], bytes);

    for split in 0..=bytes.len() {
        let mut buf = VecDeque::with_capacity(bytes.len());
        for byte in bytes[..split].iter().rev() {
            buf.push_front(*byte);
        }
        buf.extend(&bytes[split..]);
        assert_eq!(T::decode_exact(buf).unwrap(), value);
    }
    (value, tree)
}

fn prefix<T>(bytes: &[u8])
where
    T: Debug + PartialEq + WireDecode<Error = AlacError> + WireInspect<Error = AlacError>,
{
    let longer = Bytes::from([bytes, &[0x42, 0x43]].concat());
    let (report, rest) = T::inspect_prefix(longer.clone());
    let (v, tail) = T::decode_prefix(longer.clone()).unwrap();
    assert_eq!(report.parsed.unwrap(), v);
    assert_eq!(tail, rest);
    assert_eq!(tail.as_ref(), &[0x42, 0x43]);
    for result in [
        T::decode_exact(longer.clone()),
        T::inspect_bytes(longer).parsed,
    ] {
        let error = result.unwrap_err();
        assert!(matches!(
            find_source::<WireCodecError>(&error),
            Some(WireCodecError::TrailingBytes(2))
        ));
    }
}

fn truncated<T>(bytes: &[u8], start: usize)
where
    T: Debug + WireDecode<Error = AlacError> + WireInspect<Error = AlacError>,
{
    for len in start..bytes.len() {
        let mut plain = ByteReader::new(&bytes[..len]);
        let err = T::decode(&mut plain).unwrap_err();
        let (report, rest) = T::inspect_prefix(Bytes::copy_from_slice(&bytes[..len]));
        let traced = report.parsed.unwrap_err();
        assert_eq!(plain.remaining(), rest.len(), "cut {len}");
        for e in [&err, &traced] {
            assert!(
                matches!(
                    find_source::<WireCodecError>(e),
                    Some(WireCodecError::UnexpectedEof { .. })
                ),
                "{len}: {e:?}"
            );
        }
        // The two readers have different Rust call sites. The wire
        // location, reason and requested and available byte counts agree.
        let plain = err.diagnostic().unwrap();
        let inspected = traced.diagnostic().unwrap();
        assert_eq!(plain.code(), inspected.code());
        assert_eq!(plain.fields(), inspected.fields());
        let diag = &report.tree.diagnostics[0];
        let field = report.tree.get(diag.node_id).unwrap();
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(diag.span, field.span);
        assert_eq!(diag.span.end, BitPos::from_byte(len));
    }
}

#[test]
fn six_channel_cookie_preserves_every_declared_value_without_assuming_an_order() {
    let (config, tree) = record::<SpecificConfig>(SIX);
    assert_eq!(config.frame_length.get(), 4096);
    assert_eq!(config.compatible_version, CompatibleVersion::V0);
    assert_eq!(config.bit_depth.get(), 24);
    assert_eq!((config.pb, config.mb, config.kb), (40, 10, 14));
    assert_eq!(config.num_channels.get(), 6);
    assert_eq!(config.max_run, 0);
    assert_eq!(config.max_frame_bytes.unwrap().get(), 73_732);
    assert_eq!(config.avg_bit_rate.unwrap().get(), 13_824_000);
    assert_eq!(config.sample_rate.get(), 96_000);
    for (name, span, raw) in [
        ("frame_length", 0..4, 4096),
        ("compatible_version", 4..5, 0),
        ("bit_depth", 5..6, 24),
        ("pb", 6..7, 40),
        ("mb", 7..8, 10),
        ("kb", 8..9, 14),
        ("num_channels", 9..10, 6),
        ("max_run", 10..12, 0),
        ("max_frame_bytes", 12..16, 73_732),
        ("avg_bit_rate", 16..20, 13_824_000),
        ("sample_rate", 20..24, 96_000),
    ] {
        let node = tree.find_by_path(name).unwrap();
        assert_eq!(node.role(), FieldRole::Stored);
        assert_eq!(node.span.byte_range(), span);
        assert_eq!(node.value, SyntaxValue::UInt(raw));
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(span.start)),
            BitHit::Node(node.id)
        );
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ALAC_COOKIE && r.role == RefRole::Syntax)
        );
    }
    let (cookie, _) = record::<MagicCookie>(SIX);
    assert_eq!(cookie.specific(), &config);
    assert_eq!(cookie.layout(), None);
    prefix::<SpecificConfig>(SIX);
    truncated::<SpecificConfig>(SIX, 0);
    truncated::<MagicCookie>(SIX, 0);
}

#[test]
fn layouts_preserve_coded_channel_order_and_own_their_physical_ranges() {
    let (layout, _) = record::<ChannelLayoutInfo>(LAYOUT);
    assert_eq!(layout.tag, ChannelLayoutTag::Mpeg5_1D);
    let raw = [SIX.as_slice(), LAYOUT].concat();
    let (cookie, tree) = record::<MagicCookie>(&raw);
    assert_eq!(cookie.layout(), Some(layout));
    let node = tree.find_by_path("layout.tag").unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(0x007c_0006));
    assert_eq!(node.span.byte_range(), 36..40);
    assert_eq!(tree.node_at_bit(BitPos::new(39, 7)), BitHit::Node(node.id));
    prefix::<ChannelLayoutInfo>(LAYOUT);
    prefix::<MagicCookie>(&raw);
    truncated::<ChannelLayoutInfo>(LAYOUT, 0);
    truncated::<MagicCookie>(&raw, SpecificConfig::LEN + 1);
    for (i, code) in [100, 101, 113, 116, 120, 124, 142, 127]
        .into_iter()
        .enumerate()
    {
        let mut bytes = raw.clone();
        bytes[9] = i as u8 + 1;
        bytes[37] = code;
        bytes[39] = bytes[9];
        let (cookie, _) = record::<MagicCookie>(&bytes);
        assert_eq!(cookie.layout().unwrap().tag.channels(), i as u8 + 1);
    }
}

#[test]
fn nondefault_tuning_and_unknown_sizes_survive_round_trip() {
    let mut bytes = *SIX;
    bytes[5..9].copy_from_slice(&[12, 1, 0, 0]);
    bytes[10..12].copy_from_slice(&u16::MAX.to_be_bytes());
    bytes[12..20].fill(0);
    let (config, _) = record::<SpecificConfig>(&bytes);
    assert_eq!(config.bit_depth.get(), 12);
    assert_eq!((config.pb, config.mb, config.kb), (1, 0, 0));
    assert_eq!(config.max_run, u16::MAX);
    assert_eq!(config.max_frame_bytes, None);
    assert_eq!(config.avg_bit_rate, None);
}

#[test]
fn invalid_declarations_retain_the_prefix_and_identify_the_offending_field() {
    let original = [SIX.as_slice(), LAYOUT].concat();
    for (span, value, path, code) in [
        (0..4, 0, "specific.frame_length", "alac.frame_length"),
        (4..5, 1, "specific.compatible_version", "alac.version"),
        (5..6, 0, "specific.bit_depth", "alac.bit_depth"),
        (5..6, 33, "specific.bit_depth", "alac.bit_depth"),
        (9..10, 0, "specific.num_channels", "alac.channel_count"),
        (20..24, 0, "specific.sample_rate", "alac.sample_rate"),
        (27..28, 22, "layout.size", "alac.layout_size"),
        (28..29, b'x', "layout.id", "alac.layout_id"),
        (
            35..36,
            1,
            "layout.version_flags",
            "alac.layout_version_flags",
        ),
        (37..38, 99, "layout.tag", "alac.layout_tag"),
        (40..41, 2, "layout.reserved1", "alac.layout_reserved"),
        (47..48, 1, "layout.reserved2", "alac.layout_reserved"),
        (9..10, 2, "layout", "alac.layout_mismatch"),
    ] {
        let mut bytes = original.clone();
        bytes[span].fill(value);
        let mut reader = ByteReader::new(bytes.as_slice());
        let plain = MagicCookie::decode(&mut reader).unwrap_err();
        let (report, rest) = MagicCookie::inspect_prefix(Bytes::copy_from_slice(&bytes));
        assert_eq!(reader.remaining(), rest.len());
        assert_eq!(plain.diagnostic().unwrap().code(), code);
        assert_eq!(plain.diagnostic(), report.parsed.unwrap_err().diagnostic());
        let n = report.tree.find_by_path(path).unwrap();
        assert_eq!(n.status, NodeStatus::Invalid, "{path}");
        let d = &report.tree.diagnostics[0];
        assert_eq!(d.node_id, n.id);
        assert_eq!(d.span, n.span);
        if path.starts_with("layout") {
            assert_eq!(
                report
                    .tree
                    .find_by_path("specific.sample_rate")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(96_000)
            );
        }
    }
}
