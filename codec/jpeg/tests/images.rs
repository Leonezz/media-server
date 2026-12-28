use std::collections::VecDeque;

use bytes::Bytes;
use codec_jpeg::{JpegError, JpegImage, Marker, Precision, SegmentData};
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireFrame, WireInspect,
};
use yams_diagnostics::{Diagnostic, find_source};

// Two flat grey 8x8 blocks. Each restart interval is DC category 0,
// then EOB, followed by six one bits. The only Huffman code is zero.
fn grey() -> Vec<u8> {
    let mut image = vec![
        0xff, 0xd8, 0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 2, 0, 0, 1, 0, 1, 0, 0, 0xff,
        0xdb, 0, 67, 0,
    ];
    image.extend([1; 64]);
    image.extend([0xff, 0xc4, 0, 38]);
    for class in [0, 0x10] {
        image.extend([class, 1]);
        image.extend([0; 16]);
    }
    image.extend([
        0xff, 0xc0, 0, 11, 8, 0, 8, 0, 16, 1, 1, 0x11, 0, 0xff, 0xdd, 0, 4, 0, 1, 0xff, 0xda, 0, 8,
        1, 1, 0, 0, 63, 0, 0x3f, 0xff, 0xd0, 0x3f, 0xff, 0xd9,
    ]);
    assert_eq!(image.len(), 164);
    image
}

fn cover(tree: &SyntaxTree, n: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), n as u64 * 8);
    for parent in &tree.nodes {
        let mut pos = parent.span.start;
        let mut any = false;
        for child in tree.nodes.iter().filter(|c| c.parent == Some(parent.id)) {
            assert_eq!(child.span.start, pos, "{child:?}");
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            any = true;
        }
        if any {
            assert_eq!(pos, parent.span.end);
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, offset: usize, len: u64, value: u64) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(node.value, SyntaxValue::UInt(value));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, offset));
    assert_eq!(node.span.wire_bits(), len);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

#[test]
fn independent_blocks_have_exact_marker_table_and_scan_coordinates() {
    let bytes = Bytes::from(grey());
    let image = JpegImage::decode_exact(bytes.clone()).unwrap();
    let report = JpegImage::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), image);
    assert_eq!(image.dimensions(), (16, 8));
    assert_eq!(image.process(), Marker::Sof0);
    assert_eq!(image.frame().precision, Precision::Eight);
    assert_eq!(image.frame().components[0].horizontal.get(), 1);
    assert_eq!(image.segments().len(), 9);
    let SegmentData::Huffman(tables) = &image.segments()[3].data else {
        panic!()
    };
    assert_eq!(tables.len(), 2);
    assert_eq!(tables[0].symbols, [0]);
    let SegmentData::Scan { header, entropy } = &image.segments()[6].data else {
        panic!()
    };
    assert_eq!((header.start, header.end), (0, 63));
    assert_eq!(entropy.range, 158..159);
    let SegmentData::Restart(tail) = &image.segments()[7].data else {
        panic!()
    };
    assert_eq!(&bytes[tail.range.clone()], &[0x3f]);
    assert_eq!(tail.range, 161..162);
    cover(&report.tree, bytes.len());
    for (name, pos, len, raw) in [
        ("segment[0].marker", 8, 8, 0xd8),
        ("segment[1].length", 4 * 8, 16, 16),
        ("segment[1].body.minor", 12 * 8, 8, 2),
        ("segment[2].body.table[0].element[63].values", 88 * 8, 8, 1),
        ("segment[3].body.table[1].selector.class", 111 * 8, 4, 1),
        ("segment[3].body.table[1].length[0].counts", 112 * 8, 8, 1),
        ("segment[4].body.width", 136 * 8, 16, 16),
        (
            "segment[4].body.component[0].sampling.vertical",
            140 * 8 + 4,
            4,
            1,
        ),
        ("segment[5].body.mcus", 146 * 8, 16, 1),
        (
            "segment[6].body.component[0].selectors.ac",
            154 * 8 + 4,
            4,
            0,
        ),
        ("segment[7].marker", 160 * 8, 8, 0xd0),
    ] {
        field(&report.tree, name, pos, len, raw);
    }
}

#[test]
fn segmented_stuffing_marker_fill_and_embedded_end_markers_do_not_split_frames() {
    let mut raw = grey();
    raw.splice(158..159, [0xff, 0, 0xd9, 0x3f, 0xff, 0xff]);
    raw.splice(2..2, [0xff, 0xe1, 0, 6, 0xff, 0xd8, 0xff, 0xd9]);
    let first = Bytes::from(raw);
    let report = JpegImage::inspect_bytes(first.clone());
    let image = report.parsed.unwrap();
    cover(&report.tree, first.len());
    let SegmentData::Scan { entropy, .. } = &image.segments()[7].data else {
        panic!()
    };
    assert_eq!(&first[entropy.range.clone()], &[0xff, 0, 0xd9, 0x3f]);
    assert_eq!(image.segments()[8].range, 170..175);
    for split in 1..first.len() {
        let mut buf = VecDeque::with_capacity(first.len() + 1);
        let lead = buf.capacity() - split;
        buf.resize(lead, 0);
        buf.extend(&first[..split]);
        buf.drain(..lead);
        buf.extend(&first[split..]);
        assert_eq!(buf.as_slices().0.len(), split);
        assert_eq!(JpegImage::decode_exact(buf).unwrap(), image);
    }
    let joined = Bytes::from([first.as_ref(), &grey()].concat());
    let (value, tail) = JpegImage::decode_prefix(joined.clone()).unwrap();
    let (report, suffix) = JpegImage::inspect_prefix(joined.clone());
    assert_eq!(value, image);
    assert_eq!(report.parsed.unwrap(), image);
    assert_eq!(tail, suffix);
    assert_eq!(tail.as_ref(), grey());
    assert_eq!(
        JpegImage::peek_frame_len(&joined).unwrap(),
        Some(first.len())
    );
    assert!(JpegImage::decode_exact(joined.clone()).is_err());
    assert!(JpegImage::inspect_bytes(joined).parsed.is_err());
}

#[test]
fn every_short_prefix_keeps_the_same_progress_and_error() {
    let raw = Bytes::from(grey());
    for n in 0..raw.len() {
        let data = raw.slice(..n);
        assert_eq!(JpegImage::peek_frame_len(&data).unwrap(), None, "{n}");
        let mut r = ByteReader::from_bytes(data.clone());
        let err = JpegImage::decode(&mut r).unwrap_err();
        let (report, tail) = JpegImage::inspect_prefix(data.clone());
        assert_eq!(r.into_inner(), tail, "{n}");
        for error in [
            err,
            report.parsed.unwrap_err(),
            JpegImage::decode_exact(data.clone()).unwrap_err(),
            JpegImage::inspect_bytes(data).parsed.unwrap_err(),
        ] {
            assert!(
                matches!(
                    find_source::<WireCodecError>(&error),
                    Some(WireCodecError::UnexpectedEof { .. })
                ),
                "{n}: {error:?}"
            );
            assert!(error.diagnostic().is_some());
        }
        let diagnostic = &report.tree.diagnostics[0];
        let bad = report.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(bad.status, NodeStatus::Truncated, "{n}: {bad:?}");
        assert_eq!(bad.span.end, BitPos::from_byte(n), "{n}: {bad:?}");
    }
}

#[test]
fn semantic_failures_stay_at_the_offending_field() {
    for (byte, value, path) in [
        (5, 1, "segment[1].length"),
        (13, 3, "segment[1].body.units"),
        (24, 0x20, "segment[2].body.table[0].selector.precision"),
        (88, 0, "segment[2].body.table[0].element[63].values"),
        (94, 2, "segment[3].body.table[0].length[0].counts"),
        (133, 12, "segment[4].body.precision"),
        (137, 0, "segment[4].body.width"),
        (
            140,
            0x51,
            "segment[4].body.component[0].sampling.horizontal",
        ),
        (153, 2, "segment[6].body.component[0].id"),
        (154, 0x02, "segment[6].body.component[0].selectors.ac"),
        (160, 0xd1, "segment[7].marker"),
        (163, 0xd8, "segment[8].marker"),
    ] {
        let mut raw = grey();
        raw[byte] = value;
        let bytes = Bytes::from(raw);
        let mut reader = ByteReader::from_bytes(bytes.clone());
        let error = JpegImage::decode(&mut reader).unwrap_err();
        assert!(JpegImage::peek_frame_len(&bytes).is_err(), "{path}");
        let (report, tail) = JpegImage::inspect_prefix(bytes);
        assert_eq!(reader.into_inner(), tail, "{path}");
        assert_eq!(
            error.diagnostic(),
            report.parsed.unwrap_err().diagnostic(),
            "{path}"
        );
        let bad = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(bad.status, NodeStatus::Invalid, "{path}: {bad:?}");
        assert!(
            report.tree.diagnostics.iter().any(|d| d.node_id == bad.id),
            "{path}"
        );
    }
}

#[test]
fn a_complete_but_short_body_never_borrows_from_the_next_marker() {
    let mut raw = grey();
    raw[23] = 66;
    let joined = Bytes::from([raw.clone(), grey()].concat());
    for bytes in [Bytes::from(raw[..88].to_vec()), joined] {
        let error = JpegImage::peek_frame_len(&bytes).unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<JpegError>(&error)
                .any(|cause| matches!(cause, JpegError::ShortSegment(_)))
        );
        let (report, tail) = JpegImage::inspect_prefix(bytes.clone());
        assert_eq!(tail, bytes.slice(88..));
        assert!(report.parsed.is_err());
        let last = report
            .tree
            .find_by_path("segment[2].body.table[0].element[63].values")
            .unwrap();
        assert_eq!(last.status, NodeStatus::Truncated);
        assert_eq!(last.span.end, BitPos::from_byte(88));
    }
}

#[test]
fn all_marker_codes_are_reversible_except_stuffing_and_prefix() {
    for byte in 1..=254 {
        let marker = Marker::try_from(byte).unwrap();
        assert_eq!(u8::from(marker), byte);
    }
    for byte in [0, 255] {
        assert!(Marker::try_from(byte).is_err());
    }
}

#[test]
fn stuffed_zero_cannot_terminate_an_image() {
    let mut raw = grey();
    raw[163] = 0;
    assert_eq!(JpegImage::peek_frame_len(&raw).unwrap(), None);
    raw.extend([0xff, 0xd9]);
    let image = JpegImage::decode_exact(raw.as_slice()).unwrap();
    let SegmentData::Restart(entropy) = &image.segments()[7].data else {
        panic!()
    };
    assert_eq!(&raw[entropy.range.clone()], &[0x3f, 0xff, 0]);
}

#[test]
fn number_of_lines_is_bound_to_the_first_scan_only() {
    let mut raw = grey();
    raw[135] = 0;
    assert!(JpegImage::decode_exact(raw.as_slice()).is_err());
    raw.splice(162..162, [0xff, 0xdc, 0, 4, 0, 8]);
    let report = JpegImage::inspect_bytes(Bytes::from(raw.clone()));
    cover(&report.tree, raw.len());
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.frame().height, None);
    assert_eq!(parsed.dimensions(), (16, 8));
    field(&report.tree, "segment[8].body.count", 166 * 8, 16, 8);
    raw[135] = 7;
    assert!(JpegImage::decode_exact(raw.as_slice()).is_err());
    raw[135] = 8;
    raw.splice(168..168, [0xff, 0xdc, 0, 4, 0, 8]);
    assert!(JpegImage::decode_exact(raw.as_slice()).is_err());
}

fn progressive(scans: &[[u8; 3]]) -> Vec<u8> {
    let mut image = vec![0xff, 0xd8, 0xff, 0xc2, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0];
    for &[start, end, approximation] in scans {
        image.extend([0xff, 0xda, 0, 8, 1, 1, 0, start, end, approximation, 0x7f]);
    }
    image.extend([0xff, 0xd9]);
    image
}

#[test]
fn progressive_bands_refine_only_previously_transmitted_bits() {
    // Abbreviated syntax. Table availability is a separate decoder concern.
    let valid = progressive(&[
        [0, 0, 1],
        [1, 63, 1],
        [0, 0, 0x10],
        [1, 5, 0x10],
        [6, 63, 0x10],
    ]);
    let report = JpegImage::inspect_bytes(Bytes::from(valid.clone()));
    cover(&report.tree, valid.len());
    let image = report.parsed.unwrap();
    assert_eq!(image.process(), Marker::Sof2);
    assert_eq!(image.segments().len(), 8);
    assert_eq!(JpegImage::decode_exact(valid.as_slice()).unwrap(), image);
    for scans in [
        &[[1, 63, 0]][..],
        &[[0, 1, 0]],
        &[[0, 0, 0], [0, 0, 0]],
        &[[0, 0, 1], [0, 0, 0x21]],
        &[[0, 0, 2], [0, 0, 0x20]],
        &[[0, 0, 0], [1, 5, 1], [3, 7, 0x10]],
        &[[0, 0, 0], [1, 63, 1], [1, 10, 0x10], [2, 12, 0x10]],
    ] {
        let raw = progressive(scans);
        let err = JpegImage::decode_exact(raw.as_slice()).unwrap_err();
        let report = JpegImage::inspect_bytes(Bytes::from(raw));
        assert_eq!(report.parsed.unwrap_err().diagnostic(), err.diagnostic());
        assert!(!report.tree.diagnostics.is_empty(), "{scans:?}");
    }
}

#[test]
fn extended_dct_and_multiscan_components_do_not_reuse_baseline_limits() {
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xdb, 0, 131, 0x13];
    for i in 0..64 {
        bytes.extend((256u16 + i).to_be_bytes());
    }
    bytes.extend([0xff, 0xc1, 0, 14, 12, 0, 4, 0, 8, 2, 5, 0x11, 3, 7, 0x11, 3]);
    for id in [7, 5] {
        bytes.extend([0xff, 0xda, 0, 8, 1, id, 0x32, 0, 63, 0, 0x3f]);
    }
    bytes.extend([0xff, 0xd9]);
    let report = JpegImage::inspect_bytes(Bytes::from(bytes.clone()));
    cover(&report.tree, bytes.len());
    let image = report.parsed.unwrap();
    assert_eq!(image.frame().precision, Precision::Twelve);
    let SegmentData::Quantization(tables) = &image.segments()[1].data else {
        panic!()
    };
    assert_eq!(tables[0].values[63], 319);
    let mut repeated = bytes.clone();
    repeated[167] = 7;
    assert!(JpegImage::decode_exact(repeated.as_slice()).is_err());
    bytes[139] = 8;
    assert!(JpegImage::decode_exact(bytes.as_slice()).is_err());
}

#[test]
fn only_identified_jfif_app0_owns_a_thumbnail() {
    let mut bytes = grey();
    bytes[5] = 19;
    bytes[18] = 1;
    bytes[19] = 1;
    bytes.splice(20..20, [0xff, 0xd9, 0x80]);
    let report = JpegImage::inspect_bytes(Bytes::from(bytes.clone()));
    cover(&report.tree, bytes.len());
    let image = report.parsed.unwrap();
    let SegmentData::Jfif(jfif) = &image.segments()[1].data else {
        panic!()
    };
    assert_eq!(&bytes[jfif.thumbnail.clone()], &[0xff, 0xd9, 0x80]);
    bytes[18] = 2;
    assert!(JpegImage::peek_frame_len(&bytes).is_err());
    bytes[6] = b'X';
    let image = JpegImage::decode_exact(bytes.as_slice()).unwrap();
    let SegmentData::Application(payload) = &image.segments()[1].data else {
        panic!()
    };
    assert_eq!(payload.range, 6..23);
}

#[cfg(feature = "decode")]
#[path = "images/decode.rs"]
mod decode;

#[cfg(feature = "decode")]
#[path = "images/inspect.rs"]
mod inspect;

// cjpeg 3.2.1 -rgb and -grayscale -precision 12. Same seeded P6 generator
// as the 19×11 vectors in images/decode.rs, with 11×7 and -quality 85.
// The first 8 columns of the grayscale input are zero for a black DC block.
#[test]
fn adobe_transform_and_unknown_values_preserve_physical_fields() {
    use codec_jpeg::{AdobeTransform, ColorInterpretation as Color};
    let bytes = Bytes::from_static(include_bytes!("data/rgb.jpg"));
    let report = JpegImage::inspect_bytes(bytes.clone());
    let image = report.parsed.unwrap();
    assert_eq!(JpegImage::decode_exact(bytes.clone()).unwrap(), image);
    assert_eq!(image.color(), Some(Color::AdobeRgb));
    let SegmentData::Adobe(header) = &image.segments()[1].data else {
        panic!()
    };
    assert_eq!(header.version, 100);
    assert_eq!(header.transform, AdobeTransform::Direct);
    assert_eq!(header.extension, 18..18);
    cover(&report.tree, bytes.len());
    for (name, offset, width, value) in [
        ("version", 11, 16, 100),
        ("flags0", 13, 16, 0),
        ("flags1", 15, 16, 0),
        ("transform", 17, 8, 0),
    ] {
        field(
            &report.tree,
            &format!("segment[1].body.{name}"),
            offset * 8,
            width,
            value,
        );
    }
    for n in 0..=255 {
        assert_eq!(u8::from(AdobeTransform::from(n)), n);
    }
    let mut raw = bytes.to_vec();
    raw[17] = 99;
    raw[5] += 2;
    raw.splice(18..18, [0xff, 0xd9]);
    let report = JpegImage::inspect_bytes(raw.clone().into());
    cover(&report.tree, raw.len());
    let image = report.parsed.unwrap();
    let SegmentData::Adobe(h) = &image.segments()[1].data else {
        panic!()
    };
    assert_eq!(h.extension, 18..20);
    assert_eq!(u8::from(h.transform), 99);
    assert!(image.color().is_none());
    raw[6] = b'X';
    let other = JpegImage::decode_exact(raw.as_slice()).unwrap();
    assert!(matches!(
        other.segments()[1].data,
        SegmentData::Application(_)
    ));
    assert_eq!(other.color(), Some(Color::RgbIdentifiers));
}

#[test]
fn conflicting_colour_declarations_do_not_hide_components() {
    use codec_jpeg::ColorInterpretation as Color;
    let rgb = include_bytes!("data/rgb.jpg");
    let yuv = include_bytes!("data/sequential_422.jpg");
    let gray = include_bytes!("data/gray12.jpg");
    let parse = |raw: &[u8]| JpegImage::decode_exact(raw).unwrap().color();
    assert_eq!(parse(gray), Some(Color::Grayscale));
    assert_eq!(parse(yuv), Some(Color::JfifYCbCr));
    assert_eq!(
        parse(&[&yuv[..2], &yuv[20..]].concat()),
        Some(Color::ConventionalYCbCr)
    );
    let mut combined = [&yuv[..20], &rgb[2..18], &yuv[20..]].concat();
    assert_eq!(parse(&combined), None);
    combined[35] = 1;
    assert_eq!(parse(&combined), Some(Color::JfifYCbCr));
    let mut tagged = [&combined[..2], &combined[20..]].concat();
    assert_eq!(parse(&tagged), Some(Color::AdobeYCbCr));
    tagged[17] = 2;
    assert_eq!(parse(&tagged), None);
    assert_eq!(parse(&[&rgb[..18], &rgb[2..]].concat()), None);
    assert_eq!(parse(&[&yuv[..20], &yuv[2..]].concat()), None);
    assert_eq!(
        parse(&[&yuv[..2], &yuv[20..89], &yuv[2..20], &yuv[89..]].concat()),
        None
    );
}

#[test]
fn adobe_requires_a_complete_identified_body() {
    let raw = include_bytes!("data/rgb.jpg");
    for last in 11..18 {
        let mut bytes = [&raw[..last], &raw[18..]].concat();
        bytes[5] = (last - 4) as u8;
        let report = JpegImage::inspect_bytes(bytes.clone().into());
        let plain = JpegImage::decode_exact(bytes.as_slice()).unwrap_err();
        let traced = report.parsed.unwrap_err();
        let a = plain.diagnostic().unwrap();
        let b = traced.diagnostic().unwrap();
        assert_eq!((a.code(), a.fields()), (b.code(), b.fields()));
        for error in [&plain, &traced] {
            assert!(
                yams_diagnostics::typed_causes::<JpegError>(error)
                    .any(|cause| matches!(cause, JpegError::ShortSegment(_)))
            );
        }
        assert!(!report.tree.diagnostics.is_empty());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .all(|n| n.span.end <= BitPos::from_byte(last))
        );
    }
}

#[test]
fn four_channels_keep_the_adobe_colour_model_outside_display_policy() {
    use codec_jpeg::ColorInterpretation as Color;
    let rgb = include_bytes!("data/rgb.jpg");
    let mut raw = rgb[..18].to_vec();
    raw.extend_from_slice(&grey()[20..129]); // DQT and DC/AC codes for a flat block.
    raw.extend([0xff, 0xc0, 0, 20, 8, 0, 8, 0, 8, 4]);
    for id in 1..=4 {
        raw.extend([id, 0x11, 0]);
    }
    raw.extend([0xff, 0xda, 0, 14, 4]);
    for id in 1..=4 {
        raw.extend([id, 0]);
    }
    raw.extend([0, 63, 0, 0, 0xff, 0xd9]); // Four pairs of DC=0 and EOB.
    for (code, color) in [
        (0, Some(Color::AdobeCmyk)),
        (1, None),
        (2, Some(Color::AdobeYcck)),
        (3, None),
    ] {
        raw[17] = code;
        let bytes = Bytes::copy_from_slice(&raw);
        let report = JpegImage::inspect_bytes(bytes.clone());
        cover(&report.tree, bytes.len());
        let image = report.parsed.unwrap();
        assert_eq!(image.color(), color);
        assert_eq!(image.frame().components.len(), 4);
        #[cfg(feature = "decode")]
        {
            let decoded = codec_jpeg::decode::decode(bytes, &mut || false).unwrap();
            assert_eq!(decoded.planes.len(), 4);
            assert!(decoded.planes.iter().all(|p| p.samples == [128; 64]));
        }
    }
}
