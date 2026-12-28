use std::collections::VecDeque;
use wire_codec::{BitHit, BitPos, SyntaxTree, SyntaxValue};

pub fn cover(tree: &SyntaxTree, n: usize) {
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

pub fn field(tree: &SyntaxTree, path: &str, offset: usize, len: u64, value: u64) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(node.value, SyntaxValue::UInt(value));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, offset));
    assert_eq!(node.span.wire_bits(), len);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

pub fn split_at(raw: &[u8], split: usize) -> VecDeque<u8> {
    let mut segmented = VecDeque::with_capacity(raw.len() + 1);
    let lead = segmented.capacity() - split;
    segmented.resize(lead, 0);
    segmented.extend(&raw[..split]);
    segmented.drain(..lead);
    segmented.extend(&raw[split..]);
    assert_eq!(segmented.as_slices().0.len(), split);
    segmented
}
