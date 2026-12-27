mod ancillary;
mod comments;
mod frames;
mod metadata;

use crate::{ChannelAssignment, CodedNumber, FlacError, FrameBoundary, FrameHeader, StreamInfo};
use bytes::{Buf, Bytes, BytesMut};
use std::{collections::VecDeque, fmt::Debug};
use wire_codec::{
    BitCoding, BitHit, BitPos, ByteReader, ByteWriter, FieldRole, NodeStatus, SyntaxTree,
    SyntaxValue, WireCodecError, WireDecode, WireEncode, WireInspect,
};
use yams_diagnostics::Diagnostic;

// RFC 9639 Appendix D.1.1: one stereo sample. The last block may be
// shorter than the nominal 4096 samples even in a fixed-block stream.
pub(super) const EXAMPLE: &[u8] = &[
    0x66, 0x4c, 0x61, 0x43, 0x80, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x0f, 0x00,
    0x00, 0x0f, 0x0a, 0xc4, 0x42, 0xf0, 0x00, 0x00, 0x00, 0x01, 0x3e, 0x84, 0xb4, 0x18, 0x07, 0xdc,
    0x69, 0x03, 0x07, 0x58, 0x6a, 0x3d, 0xad, 0x1a, 0x2e, 0x0f, 0xff, 0xf8, 0x69, 0x18, 0x00, 0x00,
    0xbf, 0x03, 0x58, 0xfd, 0x03, 0x12, 0x8b, 0xaa, 0x9a,
];
const VARIABLE: &[u8] = &[
    0xff, 0xf9, 0x7d, 0x10, 0xfe, 0xaf, 0x9f, 0xb5, 0xa3, 0xb8, 0x80, 0xff, 0xfe, 0xac, 0x44, 0xc1,
];

pub(crate) fn check_coverage(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty());
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut pos = parent.span.start;
        let mut visited = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            if child.role() == FieldRole::Computed {
                assert_eq!(child.span.effective_bits, 0);
                continue;
            }
            assert_eq!(child.span.start, pos, "{}", child.name());
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            visited = true;
        }
        if visited {
            assert_eq!(pos, parent.span.end, "{}", parent.name());
        }
    }
}

fn check_record<T>(input: &[u8]) -> (T, SyntaxTree)
where
    T: Debug
        + PartialEq
        + WireDecode<Error = FlacError>
        + WireInspect<Error = FlacError>
        + WireEncode<Error = FlacError>,
{
    let raw = Bytes::copy_from_slice(input);
    let report = T::inspect_bytes(raw.clone());
    let value = report.parsed.unwrap();
    assert_eq!(value, T::decode_exact(raw.clone()).unwrap());
    check_coverage(&report.tree, raw.len());
    let mut output = BytesMut::from(&[0xa5][..]);
    value.encode(&mut ByteWriter::new(&mut output)).unwrap();
    assert_eq!(output[0], 0xa5);
    assert_eq!(&output[1..], input);
    let more = Bytes::from([input, &[0xf0, 0xff]].concat());
    let (traced, rest) = T::inspect_prefix(more.clone());
    let (decoded, suffix) = T::decode_prefix(more.clone()).unwrap();
    assert_eq!(value, traced.parsed.unwrap());
    assert_eq!(value, decoded);
    assert_eq!(suffix, rest);
    assert_eq!(suffix.as_ref(), [0xf0, 0xff]);
    for result in [
        T::decode_exact(more.clone()),
        T::inspect_bytes(more.clone()).parsed,
    ] {
        assert!(matches!(
            result,
            Err(FlacError::Wire(WireCodecError::TrailingBytes(2)))
        ));
    }
    for split in 0..=raw.len() {
        let mut buf = VecDeque::with_capacity(more.len());
        for &byte in more[..split].iter().rev() {
            buf.push_front(byte);
        }
        buf.extend(&more[split..]);
        let (v, mut tail) = T::decode_prefix(buf).unwrap();
        assert_eq!(v, value);
        assert_eq!(tail.copy_to_bytes(tail.remaining()), rest);
    }
    for len in 0..raw.len() {
        let mut reader = ByteReader::new(raw.slice(..len));
        let plain = T::decode(&mut reader).unwrap_err();
        let (report, rest) = T::inspect_prefix(raw.slice(..len));
        assert_eq!(reader.into_inner(), rest, "cut {len}");
        let eof = |err: FlacError| match yams_diagnostics::find_source::<WireCodecError>(&err) {
            Some(WireCodecError::UnexpectedEof {
                needed,
                remaining,
                unit,
                ..
            }) => (*needed, *remaining, *unit),
            _ => panic!("cut {len}: {err}"),
        };
        assert_eq!(eof(plain), eof(report.parsed.unwrap_err()), "cut {len}");
        let d = report.tree.diagnostics.first().unwrap();
        let node = report.tree.get(d.node_id).unwrap();
        assert_eq!(node.status, NodeStatus::Truncated, "cut {len}");
        assert_eq!(d.span.end, BitPos::from_byte(len), "cut {len}");
        assert_eq!(node.span, d.span);
    }
    (value, report.tree)
}

fn valid_info() -> StreamInfo {
    StreamInfo::decode_exact(&EXAMPLE[8..42]).unwrap()
}

#[test]
fn appendix_d_one_sample_stream() {
    let (info, tree) = check_record::<StreamInfo>(&EXAMPLE[8..42]);
    assert_eq!(info.block_sizes(), 4096..=4096);
    assert_eq!(info.min_frame_size().unwrap().get(), 15);
    assert_eq!(info.min_frame_size(), info.max_frame_size());
    assert_eq!(info.total_samples().unwrap().get(), 1);
    assert!(info.md5().is_some());
    let format = info.audio_format().unwrap();
    assert_eq!(
        (
            format.sample_rate().get(),
            format.channels(),
            format.bits_per_sample()
        ),
        (44100, 2, 16)
    );
    let channels = tree.find_by_path("properties.channels_minus_one").unwrap();
    assert_eq!(channels.value, SyntaxValue::UInt(1));
    assert_eq!(channels.span.start, BitPos::new(12, 4));
    assert_eq!(channels.span.end, BitPos::new(12, 7));
    assert_eq!(
        tree.node_at_bit(BitPos::new(12, 5)),
        BitHit::Node(channels.id)
    );
    let (header, tree) = check_record::<FrameHeader>(&EXAMPLE[42..49]);
    assert_eq!(header.coded_number(), CodedNumber::Frame(0));
    assert_eq!(header.channel_assignment(), ChannelAssignment::Stereo);
    assert_eq!(header.block_size(), 1);
    assert_eq!(header.header_crc8(), 0xbf);
    assert_eq!(
        header.sample_range(&info, FrameBoundary::Last).unwrap(),
        0..1
    );
    assert!(matches!(
        header.sample_range(&info, FrameBoundary::Interior),
        Err(FlacError::BlockSize { .. })
    ));
    let node = tree.find_by_path("prefix.channel_assignment").unwrap();
    assert_eq!(node.span.start, BitPos::from_byte(3));
    assert_eq!(node.span.end, BitPos::new(3, 4));
    assert_eq!(tree.node_at_bit(BitPos::new(3, 3)), BitHit::Node(node.id));
    let (prefix, body) = FrameHeader::decode_prefix(&EXAMPLE[42..]).unwrap();
    assert_eq!(prefix, header);
    assert_eq!(body, &EXAMPLE[49..]);
}

#[test]
fn variable_sample_number_and_longest_header() {
    let (header, tree) = check_record::<FrameHeader>(VARIABLE);
    let node = tree.find_by_path("coded_number").unwrap();
    assert_eq!(node.coding, BitCoding::Utf8Uint);
    assert_eq!(node.value, SyntaxValue::UInt(51_000_000_000));
    assert_eq!(node.span.byte_range(), 4..11);
    assert_eq!(tree.node_at_bit(BitPos::new(10, 7)), BitHit::Node(node.id));
    assert_eq!(header.coded_number(), CodedNumber::Sample(51_000_000_000));
    assert_eq!(header.block_size(), 65535);
    assert_eq!(header.sample_rate(), Some(44100));
    assert_eq!(header.bits_per_sample(), None);
    assert!(matches!(
        header.sample_range(&valid_info(), FrameBoundary::Last),
        Err(FlacError::BlockingStrategy { .. })
    ));
    let mut raw = EXAMPLE[8..42].to_vec();
    raw[..10].copy_from_slice(&[0, 16, 0xff, 0xff, 0, 0, 0, 0, 0, 0]);
    raw[17..].fill(0);
    let info = StreamInfo::decode_exact(&raw[..]).unwrap();
    assert_eq!(
        (
            info.total_samples(),
            info.md5(),
            info.min_frame_size(),
            info.max_frame_size()
        ),
        (None, None, None, None)
    );
    assert_eq!(
        header.sample_range(&info, FrameBoundary::Interior).unwrap(),
        51_000_000_000..51_000_065_535
    );
}

#[test]
fn reference_encoder_short_last_blocks_use_the_nominal_stride() {
    // libFLAC, 4096 samples per block. Inputs are integer ramps at three
    // rates. Packet positions and durations checked independently with ffprobe.
    for (properties, head, start, end, rate, channels, depth) in [
        (
            &[0x0b, 0xb8, 0x02, 0xf0, 0x00, 0x00, 0x00, 0x00],
            &[0xff, 0xf8, 0x7a, 0x18, 0x05, 0x0d, 0xbf, 0xbd][..],
            20480,
            24000,
            48000,
            2,
            16,
        ),
        (
            &[0x0a, 0xc4, 0x4b, 0x70, 0x00, 0x00, 0x00, 0x00],
            &[0xff, 0xf8, 0x69, 0x5c, 0x02, 0x07, 0xad][..],
            8192,
            8200,
            44100,
            6,
            24,
        ),
        (
            &[0x09, 0x40, 0x20, 0xf0, 0x00, 0x00, 0x00, 0x00],
            &[0xff, 0xf8, 0x6e, 0x08, 0x01, 0x06, 0x0e, 0xcd, 0xb1][..],
            4096,
            4103,
            37890,
            1,
            16,
        ),
    ] {
        let mut raw = [0; StreamInfo::LEN];
        raw[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        raw[10..18].copy_from_slice(properties);
        let info = StreamInfo::decode_exact(&raw[..]).unwrap();
        let (header, _) = check_record::<FrameHeader>(head);
        assert_eq!(header.channel_assignment().channels(), channels);
        assert_eq!(header.sample_rate(), Some(rate));
        assert_eq!(header.bits_per_sample(), Some(depth));
        assert_eq!(
            header.sample_range(&info, FrameBoundary::Last).unwrap(),
            start..end
        );
        assert!(matches!(
            header.sample_range(&info, FrameBoundary::Interior),
            Err(FlacError::BlockSize { .. })
        ));
    }
}

fn invalid<T: Debug + WireDecode<Error = FlacError> + WireInspect<Error = FlacError>>(
    raw: &[u8],
    path: &str,
    code: &str,
) {
    let mut reader = ByteReader::new(raw);
    let plain = T::decode(&mut reader).unwrap_err();
    let (report, rest) = T::inspect_prefix(Bytes::copy_from_slice(raw));
    assert_eq!(reader.remaining(), rest.len());
    assert_eq!(plain.diagnostic().unwrap().code(), code, "{path}");
    assert_eq!(plain.diagnostic(), report.parsed.unwrap_err().diagnostic());
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(node.status, NodeStatus::Invalid, "{path}");
    let d = &report.tree.diagnostics[0];
    assert_eq!(d.node_id, node.id);
    assert_eq!(d.span, node.span);
}

#[test]
fn invalid_bounds_reserved_fields_and_bad_crc_are_local() {
    for (index, byte, path, reason) in [
        (0, 0, "min_block_size", "flac.minimum_block_size"),
        (2, 0, "max_block_size", "flac.block_bounds"),
        (7, 0, "max_frame_size", "flac.frame_bounds"),
        (
            12,
            0x42,
            "properties.bits_per_sample_minus_one",
            "flac.precision",
        ),
    ] {
        let mut raw = EXAMPLE[8..42].to_vec();
        raw[index] = byte;
        if index == 7 {
            raw[9] = 1;
        }
        if index == 12 {
            raw[13] = 0;
        }
        invalid::<StreamInfo>(&raw, path, reason);
    }
    for (index, byte, path, reason) in [
        (0, 0xfe, "prefix.sync_code", "flac.sync"),
        (2, 0x09, "prefix.block_size_code", "flac.block_code"),
        (2, 0x6f, "prefix.sample_rate_code", "flac.rate_code"),
        (
            3,
            0xb8,
            "prefix.channel_assignment",
            "flac.channel_assignment",
        ),
        (3, 0x16, "prefix.bit_depth_code", "flac.depth_code"),
        (3, 0x19, "prefix.reserved_zero", "flac.reserved_bit"),
        (6, 0, "header_crc8", "flac.header_crc"),
    ] {
        let mut raw = EXAMPLE[42..49].to_vec();
        raw[index] = byte;
        invalid::<FrameHeader>(&raw, path, reason);
    }
    let mut fixed = VARIABLE.to_vec();
    fixed[1] = 0xf8;
    invalid::<FrameHeader>(&fixed, "coded_number", "flac.frame_number");
    let mut oversize = VARIABLE.to_vec();
    oversize[12] = 0xff;
    invalid::<FrameHeader>(
        &oversize,
        "uncommon_block_size_minus_one",
        "flac.block_overflow",
    );
}

#[test]
fn property_changes_remain_inspectable_but_do_not_silently_convert() {
    let format = valid_info().audio_format().unwrap();
    let header = |bytes: &[u8]| FrameHeader::decode_exact(bytes).unwrap();
    let inherited = header(&[0xff, 0xf8, 0xc0, 0x10, 0x00, 0x50]);
    assert_eq!(inherited.sample_rate(), None);
    assert_eq!(inherited.bits_per_sample(), None);
    inherited.check_format(format).unwrap();
    assert!(matches!(
        header(&[0xff, 0xf8, 0xcc, 0x18, 0x00, 0x30, 0x9e]).check_format(format),
        Err(FlacError::RateChange { actual: 48000, .. })
    ));
    assert!(matches!(
        header(&[0xff, 0xf8, 0xc9, 0x08, 0x00, 0x95]).check_format(format),
        Err(FlacError::ChannelChange { actual: 1, .. })
    ));
    assert!(matches!(
        header(&[0xff, 0xf8, 0xc9, 0x1c, 0x00, 0x96]).check_format(format),
        Err(FlacError::DepthChange { actual: 24, .. })
    ));
    let mut raw = EXAMPLE[8..42].to_vec();
    raw[10..13].copy_from_slice(&[0, 0, 2]);
    let non_audio = StreamInfo::decode_exact(raw.as_slice()).unwrap();
    assert!(matches!(non_audio.audio_format(), Err(FlacError::NonAudio)));
    let zero = header(&[0xff, 0xf8, 0xcd, 0x18, 0x00, 0x00, 0x00, 0x48]);
    assert_eq!(zero.sample_rate(), Some(0));
    assert!(matches!(
        zero.check_format(format),
        Err(FlacError::RateChange { actual: 0, .. })
    ));
}

#[test]
fn selectors_and_literals_preserve_their_original_representation() {
    let header = |codes, mode, extra: &[u8]| {
        let mut raw = vec![0xff, 0xf8, codes, mode, 0];
        raw.extend_from_slice(extra);
        raw.push(wire_codec::crc::crc8_07(0, &raw));
        let h = FrameHeader::decode_exact(&raw[..]).unwrap();
        assert_eq!(h.encode_to_vec().unwrap(), raw);
        h
    };
    for (code, count) in [
        192, 576, 1152, 2304, 4608, 256, 256, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
    ]
    .into_iter()
    .enumerate()
    {
        let code = code as u8 + 1;
        let extra: &[u8] = match code {
            6 => &[255],
            7 => &[0, 255],
            _ => &[],
        };
        assert_eq!(header(code << 4, 0, extra).block_size(), count);
    }
    for (code, hz) in [
        88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            header(0xc0 | (code as u8 + 1), 0, &[]).sample_rate(),
            Some(hz)
        );
    }
    for (code, depth) in [(1, 8), (2, 12), (4, 16), (5, 20), (6, 24), (7, 32)] {
        assert_eq!(header(0xc0, code << 1, &[]).bits_per_sample(), Some(depth));
    }
    for (code, channels) in [1, 2, 3, 4, 5, 6, 7, 8, 2, 2, 2].into_iter().enumerate() {
        assert_eq!(
            header(0xc0, (code as u8) << 4, &[])
                .channel_assignment()
                .channels(),
            channels
        );
    }
    for code in 11..=15 {
        assert!(ChannelAssignment::try_from(code).is_err());
    }
    assert_eq!(
        check_record::<FrameHeader>(&[
            0xff, 0xf8, 0xc0, 0x10, 0xfd, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf, 0xa9
        ])
        .0
        .coded_number(),
        CodedNumber::Frame(0x7fff_ffff)
    );
    assert_eq!(
        check_record::<FrameHeader>(&[
            0xff, 0xf9, 0xc0, 0x10, 0xfe, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf, 0x6c
        ])
        .0
        .coded_number(),
        CodedNumber::Sample((1 << 36) - 1)
    );
}

#[test]
fn known_sample_count_distinguishes_end_of_stream_from_an_interior_block() {
    let mut raw = EXAMPLE[8..42].to_vec();
    raw[16..18].copy_from_slice(&8192u16.to_be_bytes());
    let info = StreamInfo::decode_exact(&raw[..]).unwrap();
    let first = FrameHeader::decode_exact(&[0xff, 0xf8, 0xc0, 0x10, 0x00, 0x50][..]).unwrap();
    let second = FrameHeader::decode_exact(&[0xff, 0xf8, 0xc0, 0x10, 0x01, 0x57][..]).unwrap();
    let extra = FrameHeader::decode_exact(&[0xff, 0xf8, 0xc0, 0x10, 0x02, 0x5e][..]).unwrap();
    assert_eq!(
        first.declared_boundary(&info).unwrap(),
        Some(FrameBoundary::Interior)
    );
    assert_eq!(
        second.declared_boundary(&info).unwrap(),
        Some(FrameBoundary::Last)
    );
    assert!(matches!(
        extra.declared_boundary(&info),
        Err(FlacError::SampleEnd { .. })
    ));
    raw[16..18].fill(0);
    let unknown = StreamInfo::decode_exact(&raw[..]).unwrap();
    assert_eq!(second.declared_boundary(&unknown).unwrap(), None);
    assert_eq!(
        first.sample_range(&info, FrameBoundary::Interior).unwrap(),
        0..4096
    );
    assert_eq!(
        second.sample_range(&info, FrameBoundary::Last).unwrap(),
        4096..8192
    );
    for (header, boundary) in [
        (first, FrameBoundary::Last),
        (second, FrameBoundary::Interior),
        (extra, FrameBoundary::Last),
    ] {
        assert!(matches!(
            header.sample_range(&info, boundary),
            Err(FlacError::SampleEnd { .. })
        ));
    }
}
