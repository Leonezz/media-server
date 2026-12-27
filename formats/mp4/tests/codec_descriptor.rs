use mp4_formats::codec_descriptor::{CodecDescriptor, CodecIdentifier, CodecUseCase};
use wire_codec::{NodeStatus, SyntaxTree, SyntaxValue, TextInspect};

fn inspect(source: &str) -> (CodecDescriptor, SyntaxTree) {
    let plain = source.parse::<CodecDescriptor>().unwrap();
    let report = CodecDescriptor::inspect_text(source);
    assert_eq!(report.parsed.unwrap(), plain);
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty());
    assert!(!tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..source.len());
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut cursor = parent.span.start;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            assert_eq!(child.span.start, cursor, "{}", child.name());
            cursor = child.span.end;
        }
        if cursor != parent.span.start {
            assert_eq!(cursor, parent.span.end, "{}", parent.name());
        }
    }
    (plain, tree)
}

fn reject(source: &str) -> (usize, usize) {
    let plain = source.parse::<CodecDescriptor>().unwrap_err();
    let report = CodecDescriptor::inspect_text(source);
    let traced = report.parsed.unwrap_err();
    assert_eq!(
        (plain.field, plain.byte_offset, plain.bytes),
        (traced.field, traced.byte_offset, traced.bytes),
        "{source:?}"
    );
    let start = plain.byte_offset.unwrap();
    assert!(
        report
            .tree
            .nodes
            .iter()
            .any(|node| node.status == NodeStatus::Invalid
                && node.name() == plain.field
                && node.span.byte_range() == (start..start + plain.bytes)),
        "{source:?}"
    );
    assert!(!report.tree.diagnostics.is_empty());
    (start, plain.bytes)
}

#[cfg(feature = "av2")]
#[test]
fn av2_example_five_keeps_the_original_nested_codec_and_each_attribute_byte() {
    use wire_codec::{BitHit, BitPos};
    let source = "desc.codec=av02.0000M+colr=1.13.1+usecase=valpha";
    let (desc, tree) = inspect(source);
    assert_eq!(
        desc.codecs(),
        &[CodecIdentifier::Av2("av02.0000M".parse().unwrap())]
    );
    assert_eq!(desc.use_case(), Some(CodecUseCase::Alpha));
    assert!(desc.colour().unwrap().is_defined());
    for (path, range) in [
        ("prefix", 0..5),
        ("attribute[0].key", 5..10),
        ("attribute[0].equals", 10..11),
        ("attribute[0].codec.sample_entry_4cc", 11..15),
        ("attribute[0].codec.separator", 15..16),
        ("attribute[0].codec.VERSION", 16..17),
        ("attribute[0].codec.unused", 17..18),
        ("attribute[0].codec.max_profile_idc", 18..19),
        ("attribute[0].codec.max_level_idx", 19..20),
        ("attribute[0].codec.max_tier", 20..21),
        ("separator[0]", 21..22),
        ("attribute[1].key", 22..26),
        ("attribute[1].equals", 26..27),
        ("attribute[1].colr.colour_primaries", 27..28),
        ("attribute[1].colr.dot[0]", 28..29),
        ("attribute[1].colr.transfer_characteristics", 29..31),
        ("attribute[1].colr.dot[1]", 31..32),
        ("attribute[1].colr.matrix_coefficients", 32..33),
        ("separator[1]", 33..34),
        ("attribute[2].key", 34..41),
        ("attribute[2].equals", 41..42),
        ("attribute[2].usecase", 42..48),
    ] {
        let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node.span.byte_range(), range);
        for bit in range.start * 8..range.end * 8 {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(node.id)
            );
        }
    }
    assert_eq!(
        tree.find_by_path("attribute[1].colr.transfer_characteristics")
            .unwrap()
            .value,
        SyntaxValue::UInt(13)
    );
    for (suffix, at, bytes) in [
        ("au02.004A", 20, 0),
        ("au02.004aH", 19, 1),
        ("au02.0G4AH", 17, 1),
    ] {
        assert_eq!(
            reject(&format!("desc.codec={suffix}+colr=1.13.1")),
            (at, bytes)
        );
    }
}

#[test]
fn annex_k_example_and_multiple_layers_work_independently_of_av2() {
    let (example, tree) = inspect("desc.usecase=valpha+codec=hvc1.1.6.L93.B0+colr=1.13.1");
    assert_eq!(example.use_case(), Some(CodecUseCase::Alpha));
    assert_eq!(
        example.codecs(),
        &[CodecIdentifier::Other("hvc1.1.6.L93.B0".into())]
    );
    assert_eq!(
        tree.find_by_path("attribute[2].colr.transfer_characteristics")
            .unwrap()
            .value,
        SyntaxValue::UInt(13)
    );
    for (name, value) in [
        ("vstereo", CodecUseCase::Stereo),
        ("valphastereo", CodecUseCase::AlphaStereo),
    ] {
        let source =
            format!("desc.codec=hvc1+usecase={name}+codec=lhv1+subsample=opaque+colr=255.255.255");
        let (descriptor, tree) = inspect(&source);
        assert_eq!(descriptor.use_case(), Some(value));
        assert_eq!(
            descriptor.codecs(),
            &[
                CodecIdentifier::Other("hvc1".into()),
                CodecIdentifier::Other("lhv1".into())
            ]
        );
        assert_eq!(descriptor.subsample(), Some("opaque"));
        assert!(!descriptor.colour().unwrap().is_defined());
        assert_eq!(
            &source[tree
                .find_by_path("attribute[2].codec")
                .unwrap()
                .span
                .byte_range()],
            "lhv1"
        );
        assert!(!format!("{descriptor:?}").contains("opaque"));
    }
}

#[test]
fn malformed_or_ambiguous_attributes_fail_in_their_physical_slice() {
    for source in [
        "",
        "desc",
        "DESC.codec=hvc1+colr=1.13.1",
        "desc.",
        "desc.codec=hvc1",
        "desc.codec=hvc1+codec=lhv1",
        "desc.usecase=valpha",
        "desc.colr=1.13.1",
        "desc.codec=hvc1+",
        "desc.codec=hvc1++colr=1.13.1",
        "desc.codec+colr=1.13.1",
        "desc.codec=hvc1+subsample=",
        "desc.codec=hvc1+subsample=bad:token",
        "desc.codec=hvc1+subsample=x+subsample=x",
        "desc.codec=hvc1+usecase=unknown",
        "desc.codec=hvc1+usecase=valpha+usecase=valpha",
        "desc.codec=hvc1+unknown=x",
        "desc.codec=hvc1+colr=1.13.1+colr=1.13.1",
        "desc.codec=hvc1+colr=1.13.1.0",
        "desc.codec=hvc1+colr=1.13.",
        "desc.codec=hvc1+colr=1.13",
        "desc.codec=hvc1+colr=1.256.1",
        "desc.codec=hvc1+colr=0.13.1",
        "desc.codec=hvc1+colr=1.3.1",
        "desc.codec=hvc1+colr=1.13.3",
        "desc.codec=hvc1+colr=1.界.1",
        "desc.codec=hvc1+colr=1.13.1 ",
        "desc.codec=hvc1.+colr=1.13.1",
        "desc.codec=+usecase=valpha",
        "desc.codec=hvc+usecase=valpha",
        "desc.codec=hvc1+usecase=valpha=valpha",
    ] {
        reject(source);
    }
    assert_eq!(reject("desc.codec=hvc1+colr=1.界.1"), (23, 3));
}

#[test]
fn parser_bounds_long_identifiers_and_layer_lists_before_retention() {
    let prefix = "desc.codec=hvc1+subsample=";
    let max = format!(
        "{prefix}{}",
        "x".repeat(CodecDescriptor::MAX_BYTES - prefix.len())
    );
    assert!(max.parse::<CodecDescriptor>().is_ok());
    reject(&(max + "x"));
    let list = |count| format!("desc.{}colr=1.13.1", "codec=hvc1+".repeat(count));
    assert_eq!(
        list(CodecDescriptor::MAX_ATTRIBUTES - 1)
            .parse::<CodecDescriptor>()
            .unwrap()
            .codecs()
            .len(),
        CodecDescriptor::MAX_ATTRIBUTES - 1
    );
    reject(&list(CodecDescriptor::MAX_ATTRIBUTES));
}
