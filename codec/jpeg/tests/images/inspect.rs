//! Inspection and reconstruction use the same T.81 entropy grammar.
use bytes::Bytes;
use codec_jpeg::{
    EntropySegment, JpegImage, SegmentData,
    decode::{DecodeError, decode, inspect},
};
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode};
use yams_diagnostics::Diagnostic;

use super::{cover, grey};

fn leaf(tree: &SyntaxTree, byte: usize, bit: u8) -> &wire_codec::SyntaxNode {
    let BitHit::Node(id) = tree.node_at_bit(BitPos::new(byte as u32, bit)) else {
        panic!("missing {byte}:{bit}")
    };
    let n = tree.get(id).unwrap();
    assert!(
        !matches!(
            n.value,
            SyntaxValue::OmittedRange { .. } | SyntaxValue::Group | SyntaxValue::BytesRange { .. }
        ),
        "{}",
        tree.node_path(n.id)
    );
    n
}

#[test]
fn physical_focus_selects_the_correct_restart_and_never_includes_the_marker() {
    let raw = Bytes::from(grey());
    for (focus, start, other, index) in [(None, 158, 161, 0), (Some(161), 161, 158, 1)] {
        let report = inspect(raw.clone(), focus, &mut || false);
        assert_eq!(
            report.parsed.unwrap(),
            JpegImage::decode_exact(raw.clone()).unwrap()
        );
        let tree = report.tree;
        cover(&tree, raw.len());
        let folded = tree.omitted_ranges();
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].span.byte_range(), other..other + 1);
        assert_eq!(folded[0].desc, EntropySegment::F.range.descriptor());
        let dc = leaf(&tree, start, 0);
        assert_eq!(dc.name(), "prefix");
        let path = tree.node_path(dc.id);
        assert!(
            path.ends_with(&format!(
                "data.mcu[{index}].component[0].block[0].dc.code.position[0].prefix"
            )),
            "{path}"
        );
        assert_eq!(tree.find_by_path(&path).unwrap().id, dc.id);
        assert_eq!(leaf(&tree, start, 1).name(), "prefix");
        assert_eq!(leaf(&tree, start, 2).name(), "pad");
        assert_eq!(leaf(&tree, 160, 5).name(), "marker");
    }
    let report = inspect(raw, Some(160), &mut || false);
    assert!(report.parsed.is_ok());
    assert_eq!(report.tree.omitted_ranges().len(), 2);
}

#[test]
fn all_mcus_sharing_a_byte_are_visible_even_when_the_interval_is_large() {
    // 4096 one-component MCUs with two bits each. No restart markers.
    let mut bytes = grey();
    bytes[136..138].copy_from_slice(&32768u16.to_be_bytes());
    bytes.drain(142..148);
    bytes.splice(152..156, std::iter::repeat_n(0, 1024));
    let raw = Bytes::from(bytes);
    for byte in [152, 157, 1175] {
        let report = inspect(raw.clone(), Some(byte), &mut || false);
        report.parsed.unwrap();
        let tree = report.tree;
        cover(&tree, raw.len());
        assert!(tree.nodes.len() < 400);
        for bit in 0..8 {
            let n = leaf(&tree, byte, bit);
            assert_eq!(n.name(), "prefix");
            let index = (byte - 152) * 4 + usize::from(bit / 2);
            assert!(tree.node_path(n.id).contains(&format!("mcu[{index}].")));
        }
        assert_eq!(
            tree.omitted_ranges()
                .iter()
                .map(|n| n.span.effective_bits)
                .sum::<u32>(),
            8192 - 8
        );
    }
}

#[test]
fn every_entropy_byte_has_bit_owners_including_progressive_corrections_and_stuffing() {
    let mut stuffing = 0;
    let mut corrections = 0;
    for vector in [
        include_bytes!("../data/progressive_420.jpg").as_slice(),
        include_bytes!("../data/progressive_411.jpg"),
        include_bytes!("../data/progressive_440.jpg"),
        include_bytes!("../data/split_444.jpg"),
        include_bytes!("../data/sequential_422.jpg"),
        include_bytes!("../data/gray12.jpg"),
        include_bytes!("../data/rgb.jpg"),
    ] {
        let raw = Bytes::from_static(vector);
        let image = JpegImage::decode_exact(raw.clone()).unwrap();
        for segment in image.segments() {
            let (SegmentData::Scan { entropy, .. } | SegmentData::Restart(entropy)) = &segment.data
            else {
                continue;
            };
            for byte in entropy.range.clone() {
                let report = inspect(raw.clone(), Some(byte), &mut || false);
                assert_eq!(report.parsed.unwrap(), image);
                let tree = report.tree;
                assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
                for bit in 0..8 {
                    let n = leaf(&tree, byte, bit);
                    assert_eq!(n.status, NodeStatus::Ok);
                    if n.name() == "stuffing" {
                        assert_eq!(&raw[byte - 1..=byte], &[0xff, 0]);
                        assert_eq!(n.span.byte_range(), byte..byte + 1);
                        stuffing += 1;
                    } else {
                        assert_eq!(n.span.wire_bits(), 1);
                        assert_eq!(n.span.start, BitPos::new(byte as u32, bit));
                        if n.name() == "bit" {
                            corrections += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(stuffing > 0 && corrections > 0, "{stuffing} {corrections}");
}

#[test]
fn failures_keep_the_original_cause_and_local_bit_diagnostic() {
    for (offset, replacement, status) in [
        (158, &[0x80][..], NodeStatus::Truncated),
        (161, &[0x00][..], NodeStatus::Invalid),
    ] {
        let mut bytes = grey();
        bytes.splice(offset..offset + 1, replacement.iter().copied());
        let raw = Bytes::from(bytes);
        let error = decode(raw.clone(), &mut || false).unwrap_err();
        let report = inspect(raw.clone(), Some(0), &mut || false);
        let issue = report.parsed.unwrap_err();
        assert!(matches!(issue, DecodeError::Interval(_)));
        assert_eq!(error.diagnostic(), issue.diagnostic());
        let tree = report.tree;
        let failed = tree.get(tree.diagnostics.first().unwrap().node_id).unwrap();
        assert_eq!(failed.status, status);
        assert!(failed.span.start >= BitPos::new(offset as u32, 0));
        assert!(failed.span.end <= BitPos::new(offset as u32 + 1, 0));
        assert_eq!(
            tree.omitted_ranges()
                .iter()
                .filter(|n| n.desc == EntropySegment::F.range.descriptor())
                .count(),
            usize::from(offset == 161)
        );
        if offset == 161 {
            let selected = inspect(raw, Some(158), &mut || false);
            assert_eq!(
                selected.parsed.unwrap_err().diagnostic(),
                issue.diagnostic()
            );
            assert_eq!(leaf(&selected.tree, 158, 0).name(), "prefix");
            assert!(!selected.tree.diagnostics.is_empty());
        }
        assert_eq!(leaf(&tree, 160, 1).name(), "marker");
    }
    let raw = Bytes::from(grey());
    let mut checks = 0;
    let mut count = || {
        checks += 1;
        false
    };
    inspect(raw.clone(), None, &mut count).parsed.unwrap();
    for stop in 1..=checks {
        let mut n = 0;
        let report = inspect(raw.clone(), None, &mut || {
            n += 1;
            n == stop
        });
        assert!(
            matches!(report.parsed, Err(DecodeError::Cancelled)),
            "{stop}"
        );
    }
    assert!(matches!(
        inspect(raw.clone(), Some(raw.len()), &mut || false).parsed,
        Err(DecodeError::Invalid {
            field: "focus_byte",
            ..
        })
    ));
}
