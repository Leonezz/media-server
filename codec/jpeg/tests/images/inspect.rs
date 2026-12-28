//! Inspection and reconstruction use the same T.81 entropy grammar.
use bytes::Bytes;
use codec_jpeg::{
    EntropySegment, JpegImage, SegmentData,
    decode::{DecodeError, decode, inspect},
};
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode};
use yams_diagnostics::Diagnostic;

use super::{
    cover,
    decode::{progressive_header, scan},
    grey,
};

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

#[test]
fn cancelled_inspection_does_not_start_marker_tracing() {
    let report = inspect(Bytes::from(grey()), None, &mut || true);
    assert!(matches!(report.parsed, Err(DecodeError::Cancelled)));
    assert!(report.tree.nodes.is_empty());
}

#[test]
fn output_budget_cannot_mask_later_restart_failure_or_reject_valid_entropy() {
    use wire_codec::WireInspect;
    fn padded(count: usize) -> Bytes {
        let mut bytes = grey();
        bytes.splice(
            162..162,
            std::iter::repeat_n([0xff, 0xfe, 0, 2], count).flatten(),
        );
        Bytes::from(bytes)
    }
    // Derive the boundary from the real marker grammar. The nearly full
    // image fits by itself but the additional entropy subtree cannot fit.
    let cost = |n| JpegImage::inspect_bytes(padded(n)).tree.nodes.len();
    let full = 32768;
    let base = cost(0);
    let just_fits = (cost(full) - base) / (cost(1) - base);
    for count in [full, just_fits] {
        let raw = padded(count);
        assert_eq!(
            JpegImage::inspect_bytes(raw.clone())
                .tree
                .output_budget_exhausted,
            count == full
        );
        let expected = decode(raw.clone(), &mut || false).unwrap().image;
        let report = inspect(raw.clone(), None, &mut || false);
        assert_eq!(report.parsed.unwrap(), expected);
        assert!(report.tree.output_budget_exhausted);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.omitted_ranges().len(), 2);

        for bad in [158, 161] {
            let mut bytes = raw.to_vec();
            bytes[bad] = 0;
            let broken = Bytes::from(bytes);
            let error = decode(broken.clone(), &mut || false).unwrap_err();
            let report = inspect(broken, None, &mut || false);
            let issue = report.parsed.unwrap_err();
            assert!(matches!(issue, DecodeError::Interval(_)));
            assert_eq!(issue.diagnostic(), error.diagnostic());
            assert!(report.tree.output_budget_exhausted);
            let ranges: Vec<_> = report
                .tree
                .omitted_ranges()
                .into_iter()
                .map(|n| n.span.byte_range())
                .collect();
            assert_eq!(ranges.len(), usize::from(bad == 161));
            if bad == 161 {
                assert_eq!(ranges[0], 158..159);
            }
            let failed = report
                .tree
                .nodes
                .iter()
                .find(|n| {
                    n.desc == EntropySegment::F.range.descriptor()
                        && n.span.byte_range().start == bad
                })
                .unwrap();
            assert!(matches!(failed.value, SyntaxValue::BytesRange { .. }));
        }
    }
}

#[test]
fn implicit_mcus_have_exact_zero_width_ranges_even_between_symbols_in_one_byte() {
    let mut bytes = progressive_header();
    bytes[137] = 32;
    bytes[128] = 0x10; // Two successive EOB runs of length two.
    scan(&mut bytes, [0, 0, 0], &[0x0f]);
    scan(&mut bytes, [1, 63, 0], &[0x0f]);
    let byte = bytes.len() - 1;
    bytes.extend([0xff, 0xd9]);
    let report = inspect(Bytes::from(bytes), Some(byte), &mut || false);
    report.parsed.unwrap();
    let tree = report.tree;
    let implicit: Vec<_> = tree
        .omitted_ranges()
        .into_iter()
        .filter(|n| n.span.effective_bits == 0)
        .collect();
    assert_eq!(implicit.len(), 2);
    for (i, node) in implicit.iter().enumerate() {
        let bit = 2 * i as u8;
        let n = leaf(&tree, byte, bit);
        assert!(tree.node_path(n.id).contains(&format!("data.mcu[{bit}].")));
        assert_eq!(node.span.start, BitPos::new(byte as u32, bit + 2));
        assert_eq!(node.span.start, node.span.end);
        assert_eq!(
            node.value,
            SyntaxValue::OmittedRange {
                start_index: u32::from(bit) + 1,
                end_index: u32::from(bit) + 2,
                total: 4
            }
        );
    }
    assert_eq!(leaf(&tree, byte, 4).name(), "pad");
}

#[test]
fn focused_stuffing_after_a_final_one_bit_refinement_keeps_all_physical_bits() {
    let mut bytes = progressive_header();
    bytes[137] = 8;
    scan(&mut bytes, [0, 0, 1], &[0x7f]);
    scan(&mut bytes, [0, 0, 0x10], &[0xff, 0]);
    let byte = bytes.len() - 1;
    bytes.extend([0xff, 0xd9]);
    let report = inspect(Bytes::from(bytes), Some(byte), &mut || false);
    report.parsed.unwrap();
    for bit in 0..8 {
        let n = leaf(&report.tree, byte, bit);
        assert_eq!(n.name(), "stuffing");
        assert_eq!(n.span.byte_range(), byte..byte + 1);
    }
}

#[test]
fn failure_only_folds_verified_mcus_before_the_fault() {
    let mut bytes = grey();
    bytes[137] = 88; // Eleven MCUs, the ninth is damaged.
    bytes.drain(142..148);
    bytes.splice(152..156, [0, 0, 0x80]);
    let raw = Bytes::from(bytes);
    let expected = decode(raw.clone(), &mut || false).unwrap_err();
    let report = inspect(raw, Some(152), &mut || false);
    assert_eq!(
        report.parsed.unwrap_err().diagnostic(),
        expected.diagnostic()
    );
    let tree = report.tree;
    assert_eq!(leaf(&tree, 152, 0).name(), "prefix");
    let ranges = tree.omitted_ranges();
    assert_eq!(ranges.len(), 1);
    assert_eq!(
        ranges[0].value,
        SyntaxValue::OmittedRange {
            start_index: 4,
            end_index: 8,
            total: 11
        }
    );
    assert_eq!(ranges[0].span.byte_range(), 153..154);
    assert!(
        tree.node_path(tree.diagnostics[0].node_id)
            .contains("mcu[8]")
    );

    let mut bytes = grey();
    bytes[137] = 24;
    bytes.splice(162..162, [0xff, 0xd1, 0x3f]);
    bytes[161] = 0x80;
    let report = inspect(Bytes::from(bytes), Some(164), &mut || false);
    assert!(matches!(report.parsed, Err(DecodeError::Interval(_))));
    let tree = report.tree;
    assert_eq!(tree.omitted_ranges().len(), 1);
    assert_eq!(tree.omitted_ranges()[0].span.byte_range(), 158..159);
    assert!(
        tree.node_path(tree.diagnostics[0].node_id)
            .contains("mcu[1]")
    );
    let pending = tree
        .nodes
        .iter()
        .find(|n| {
            n.desc == EntropySegment::F.range.descriptor() && n.span.byte_range().start == 164
        })
        .unwrap();
    assert!(matches!(pending.value, SyntaxValue::BytesRange { .. }));
}

#[test]
fn an_unselected_scan_reports_a_run_past_its_last_mcu() {
    let mut bytes = progressive_header();
    bytes[128] = 0x10;
    scan(&mut bytes, [0, 0, 0], &[0x3f]);
    scan(&mut bytes, [1, 63, 0], &[0x7f]);
    let byte = bytes.len() - 1;
    bytes.extend([0xff, 0xd9]);
    let raw = Bytes::from(bytes);
    let expected = decode(raw.clone(), &mut || false).unwrap_err();
    let report = inspect(raw, None, &mut || false);
    assert_eq!(
        report.parsed.unwrap_err().diagnostic(),
        expected.diagnostic()
    );
    let tree = report.tree;
    assert!(!tree.diagnostics.is_empty());
    let ranges = tree.omitted_ranges();
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].span.byte_range(), byte..byte + 1);
    assert_eq!(ranges[0].span.effective_bits, 2);
    assert_eq!(
        ranges[0].value,
        SyntaxValue::OmittedRange {
            start_index: 0,
            end_index: 2,
            total: 2
        }
    );
}
