//! Library-level bounded MP4 box inspection and lazy `OmittedRange` expansion helpers.

use std::borrow::Cow;

use bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, InspectOptions, InspectReport, NodeId, NodeStatus, SyntaxNode, SyntaxTree,
    SyntaxValue, TableSelection, TableWindow, WireInspect, WireInspectWith,
};

use crate::{
    boxes::{
        ChunkOffsetBox, CompactSampleSizeBox, CompositionOffsetBox, EditListBox,
        SampleDependencyTypeBox, SampleSizeBox, SampleToChunkBox, SampleToGroupBox,
        SegmentIndexBox, SyncSampleBox, TimeToSampleBox, TrackFragmentRandomAccessBox, TrackRunBox,
    },
    errors::Mp4FormatError,
    mp4_box::Mp4Box,
};

const MAX_BYTE_DRILL_DEPTH: usize = 8;
const MAX_PATH_EXPANSIONS: usize = 32;
const MAX_LEAF_EXPANSIONS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mp4TableKind {
    Stts,
    Ctts,
    Stsc,
    Stsz,
    Stz2,
    ChunkOffset,
    Stss,
    Sdtp,
    Sbgp,
    Trun,
    Elst,
    Sidx,
    Tfra,
}

impl Mp4TableKind {
    fn from_scope_name(name: &str) -> Option<Self> {
        Some(match name {
            "stts" => Self::Stts,
            "ctts" => Self::Ctts,
            "stsc" => Self::Stsc,
            "stsz" => Self::Stsz,
            "stz2" => Self::Stz2,
            "stco" | "chunk_offset_box" => Self::ChunkOffset,
            "stss" => Self::Stss,
            "sdtp" => Self::Sdtp,
            "sbgp" => Self::Sbgp,
            "trun" | "truns" => Self::Trun,
            "elst" => Self::Elst,
            "sidx" => Self::Sidx,
            "tfra" | "tfras" => Self::Tfra,
            _ => return None,
        })
    }

    fn inspect_slice(
        self,
        slice: Bytes,
        options: InspectOptions,
        is_co64: bool,
    ) -> Option<SyntaxTree> {
        match self {
            Self::Stts => {
                let rep = TimeToSampleBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Ctts => {
                let rep = CompositionOffsetBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Stsc => {
                let rep = SampleToChunkBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Stsz => {
                let rep = SampleSizeBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Stz2 => {
                let rep = CompactSampleSizeBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::ChunkOffset => {
                let rep = ChunkOffsetBox::inspect_bytes_with_options(slice, is_co64, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Stss => {
                let rep = SyncSampleBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Sdtp => {
                let rep = SampleDependencyTypeBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Sbgp => {
                let rep = SampleToGroupBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Trun => {
                let rep = TrackRunBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Elst => {
                let rep = EditListBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Sidx => {
                let rep = SegmentIndexBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
            Self::Tfra => {
                let rep = TrackFragmentRandomAccessBox::inspect_bytes_with_options(slice, options);
                rep.parsed.is_ok().then_some(rep.tree)
            }
        }
    }
}

/// Inspect a top-level MP4 box with custom bounded-table [`InspectOptions`].
pub fn inspect_box_with_options(
    bytes: Bytes,
    options: InspectOptions,
) -> InspectReport<Mp4Box, Mp4FormatError> {
    Mp4Box::inspect_bytes_with_options(bytes, options)
}

/// Inspect a top-level MP4 box, materializing the `page_size`-aligned table page covering `byte_offset`.
pub fn inspect_box_for_byte(
    bytes: Bytes,
    byte_offset: usize,
    page_size: usize,
) -> InspectReport<Mp4Box, Mp4FormatError> {
    let options = InspectOptions::default()
        .with_table_selection(TableSelection::containing_byte(byte_offset, page_size));
    inspect_box_with_options(bytes, options)
}

/// Inspect a top-level MP4 box, materializing `window` for the table whose first entry starts at `table_start_byte`.
pub fn inspect_box_table_window(
    bytes: Bytes,
    table_start_byte: usize,
    window: TableWindow,
) -> InspectReport<Mp4Box, Mp4FormatError> {
    let options = InspectOptions::default()
        .with_table_selection(TableSelection::window_at(table_start_byte, window));
    inspect_box_with_options(bytes, options)
}

fn has_children(tree: &SyntaxTree, node_id: NodeId) -> bool {
    tree.nodes.iter().any(|n| n.parent == Some(node_id))
}

fn enclosing_table_scope(tree: &SyntaxTree, node_id: NodeId) -> Option<(NodeId, Mp4TableKind)> {
    let mut cur = tree.get(node_id)?.parent;
    while let Some(node) = cur.and_then(|id| tree.get(id)) {
        if matches!(node.value, SyntaxValue::OmittedRange { .. }) {
            cur = node.parent;
            continue;
        }
        return Mp4TableKind::from_scope_name(node.name()).map(|kind| (node.id, kind));
    }
    None
}

fn is_co64_scope(tree: &SyntaxTree, table_scope_id: NodeId, stride: usize) -> bool {
    let mut cur = tree.get(table_scope_id).and_then(|n| n.parent);
    while let Some(node) = cur.and_then(|id| tree.get(id)) {
        if node.name() == "child_box" {
            if let Some(meaning) = node.meaning.as_deref() {
                return meaning == "co64";
            }
            break;
        }
        if node.name() == "box_payload" {
            cur = node.parent;
            continue;
        }
        break;
    }
    stride == 8
}

/// Return true if `node_id` is an unexpanded [`SyntaxValue::OmittedRange`] inside a recognized MP4 table box.
pub fn can_expand_omitted_range(tree: &SyntaxTree, node_id: NodeId) -> bool {
    let Some(node) = tree.get(node_id) else {
        return false;
    };
    let SyntaxValue::OmittedRange {
        start_index,
        end_index,
        ..
    } = node.value
    else {
        return false;
    };
    start_index < end_index
        && !has_children(tree, node_id)
        && enclosing_table_scope(tree, node_id).is_some()
}

/// Lazily expand one unexpanded MP4 [`SyntaxValue::OmittedRange`] node in-place.
///
/// Ranges larger than `page_size` are split into at most `page_size` balanced child
/// `OmittedRange` groups using exact byte spans without re-parsing. Ranges of at most
/// `page_size` entries re-inspect only the enclosing table box slice and splice the
/// materialized entries (with shifted `BitSpan`s and original indices) beneath `node_id`.
pub fn expand_omitted_range(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    node_id: NodeId,
    page_size: usize,
) -> bool {
    if !can_expand_omitted_range(tree, node_id) {
        return false;
    }
    let Some(node) = tree.get(node_id) else {
        return false;
    };
    let SyntaxValue::OmittedRange {
        start_index,
        end_index,
        total,
    } = node.value
    else {
        return false;
    };
    let desc = node.desc;
    let parent_depth = node.depth;
    let range = node.span.byte_range();
    let count = end_index.saturating_sub(start_index) as usize;
    let page = page_size.max(1);
    if count == 0 || range.end > raw_bytes.len() || !range.len().is_multiple_of(count) {
        return false;
    }
    let stride = range.len() / count;
    if stride == 0 {
        return false;
    }
    let Some((table_scope_id, kind)) = enclosing_table_scope(tree, node_id) else {
        return false;
    };

    if count > page {
        let mut group_size = page;
        while count.div_ceil(group_size) > page {
            let next = group_size.saturating_mul(page);
            if next == group_size {
                break;
            }
            group_size = next;
        }
        let mut offset = 0usize;
        while offset < count {
            let group_len = group_size.min(count - offset);
            let g_start = start_index.saturating_add(offset as u32);
            let g_end = g_start.saturating_add(group_len as u32);
            let byte_start = range.start + offset * stride;
            let byte_end = byte_start + group_len * stride;
            tree.nodes.push(SyntaxNode {
                id: NodeId(tree.nodes.len() as u32),
                parent: Some(node_id),
                depth: parent_depth.saturating_add(1),
                desc,
                index: None,
                span: BitSpan::from_byte_range(byte_start, byte_end),
                coding: BitCoding::Group,
                value: SyntaxValue::OmittedRange {
                    start_index: g_start,
                    end_index: g_end,
                    total,
                },
                meaning: Some(Cow::Owned(format!(
                    "{group_len} entries ({g_start}..{g_end} of {total})"
                ))),
                status: NodeStatus::Ok,
            });
            offset += group_len;
        }
        return true;
    }

    let Some(table_node) = tree.get(table_scope_id) else {
        return false;
    };
    let table_range = table_node.span.byte_range();
    if table_range.end > raw_bytes.len()
        || table_range.start > range.start
        || range.end > table_range.end
    {
        return false;
    }
    let Some(prefix_bytes) = (start_index as usize).checked_mul(stride) else {
        return false;
    };
    let Some(entries_start_abs) = range.start.checked_sub(prefix_bytes) else {
        return false;
    };
    let Some(entries_start_rel) = entries_start_abs.checked_sub(table_range.start) else {
        return false;
    };

    let is_co64 = kind == Mp4TableKind::ChunkOffset && is_co64_scope(tree, table_scope_id, stride);
    let table_slice = raw_bytes.slice(table_range.clone());
    let options = InspectOptions::default().with_table_selection(TableSelection::window_at(
        entries_start_rel,
        TableWindow::new(start_index as usize, end_index as usize),
    ));
    let Some(sub_tree) = kind.inspect_slice(table_slice, options, is_co64) else {
        return false;
    };
    splice_entry_subtrees(
        tree,
        node_id,
        parent_depth,
        desc,
        start_index,
        end_index,
        table_range.start as u32,
        sub_tree,
    )
}

#[allow(clippy::too_many_arguments)]
fn splice_entry_subtrees(
    tree: &mut SyntaxTree,
    parent: NodeId,
    parent_depth: u16,
    desc: &'static wire_codec::FieldDescriptor,
    start_index: u32,
    end_index: u32,
    base_shift: u32,
    sub_tree: SyntaxTree,
) -> bool {
    let mut children: Vec<Vec<NodeId>> = vec![Vec::new(); sub_tree.nodes.len()];
    for node in &sub_tree.nodes {
        if let Some(pid) = node.parent
            && let Some(list) = children.get_mut(pid.index())
        {
            list.push(node.id);
        }
    }
    let roots: Vec<NodeId> = sub_tree
        .nodes
        .iter()
        .filter(|n| {
            n.parent == Some(NodeId(0))
                && std::ptr::eq(n.desc, desc)
                && !matches!(n.value, SyntaxValue::OmittedRange { .. })
                && n.index
                    .is_some_and(|idx| idx >= start_index && idx < end_index)
        })
        .map(|n| n.id)
        .collect();
    if roots.is_empty() {
        return false;
    }

    let mut id_map: Vec<Option<NodeId>> = vec![None; sub_tree.nodes.len()];
    let mut stack: Vec<NodeId> = roots.into_iter().rev().collect();
    let mut spliced = 0usize;
    while let Some(old_id) = stack.pop() {
        let Some(old_node) = sub_tree.get(old_id) else {
            continue;
        };
        let new_parent = if old_node.parent == Some(NodeId(0)) {
            parent
        } else {
            let Some(pid) = old_node.parent.and_then(|p| id_map[p.index()]) else {
                continue;
            };
            pid
        };
        let new_id = NodeId(tree.nodes.len() as u32);
        id_map[old_id.index()] = Some(new_id);
        let mut node = old_node.clone();
        node.id = new_id;
        node.parent = Some(new_parent);
        node.depth = parent_depth.saturating_add(old_node.depth);
        node.span = node.span.shifted_bytes(base_shift);
        if let SyntaxValue::BytesRange { start, len } = node.value {
            node.value = SyntaxValue::BytesRange {
                start: start.saturating_add(base_shift),
                len,
            };
        }
        tree.nodes.push(node);
        spliced += 1;
        if let Some(ch) = children.get(old_id.index()) {
            for &cid in ch.iter().rev() {
                stack.push(cid);
            }
        }
    }

    for mut diag in sub_tree.diagnostics {
        if let Some(new_id) = id_map.get(diag.node_id.index()).copied().flatten() {
            diag.node_id = new_id;
            diag.span = diag.span.shifted_bytes(base_shift);
            tree.diagnostics.push(diag);
        }
    }
    for mut att in sub_tree.attachments {
        if let Some(new_id) = id_map.get(att.parent_node.index()).copied().flatten() {
            att.parent_node = new_id;
            tree.attachments.push(att);
        }
    }
    tree.output_budget_exhausted |= sub_tree.output_budget_exhausted;
    spliced > 0
}

/// Return true if an unexpanded MP4 [`SyntaxValue::OmittedRange`] covers `byte_offset`.
pub fn can_expand_omitted_ranges_for_byte(tree: &SyntaxTree, byte_offset: usize) -> bool {
    tree.omitted_ranges()
        .into_iter()
        .any(|n| n.span.byte_range().contains(&byte_offset) && can_expand_omitted_range(tree, n.id))
}

/// Repeatedly expand nested MP4 [`SyntaxValue::OmittedRange`] nodes covering `byte_offset`.
pub fn expand_omitted_ranges_for_byte(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    byte_offset: usize,
    page_size: usize,
) -> bool {
    let mut expanded_any = false;
    for _ in 0..MAX_BYTE_DRILL_DEPTH {
        let target = tree
            .omitted_ranges()
            .into_iter()
            .filter(|n| {
                n.span.byte_range().contains(&byte_offset) && can_expand_omitted_range(tree, n.id)
            })
            .max_by_key(|n| (n.depth, n.id.0))
            .map(|n| n.id);
        let Some(node_id) = target else {
            break;
        };
        if !expand_omitted_range(tree, raw_bytes, node_id, page_size) {
            break;
        }
        expanded_any = true;
    }
    expanded_any
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRangeQuery<'a> {
    prefix: Vec<&'a str>,
    field_name: &'a str,
    start: u32,
    end: u32,
}

fn strip_root_prefix<'a>(tree: &SyntaxTree, query: &'a str) -> &'a str {
    let trimmed = query.trim();
    tree.root()
        .and_then(|r| {
            trimmed
                .strip_prefix(r.name())
                .and_then(|rest| rest.strip_prefix('.'))
        })
        .unwrap_or(trimmed)
}

fn parse_bracket_segment(seg: &str) -> Option<(&str, u32, u32)> {
    let (name, rest) = seg.split_once('[')?;
    let inner = rest.strip_suffix(']')?;
    if name.is_empty() {
        return None;
    }
    if let Some((lo, hi)) = inner.split_once("..") {
        let start = lo.parse::<u32>().ok()?;
        let end = hi.parse::<u32>().ok()?;
        (start < end).then_some((name, start, end))
    } else {
        let idx = inner.parse::<u32>().ok()?;
        let end = idx.checked_add(1)?;
        Some((name, idx, end))
    }
}

fn split_path_segments(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut bracket_depth = 0usize;
    for (idx, ch) in path.char_indices() {
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '.' if bracket_depth == 0 => {
                if idx > start {
                    out.push(&path[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < path.len() {
        out.push(&path[start..]);
    }
    out
}

fn parse_range_queries(stripped: &str) -> Vec<ParsedRangeQuery<'_>> {
    let segments = split_path_segments(stripped);
    let mut out = Vec::new();
    for (pos, seg) in segments.iter().enumerate().rev() {
        if let Some((field_name, start, end)) = parse_bracket_segment(seg) {
            out.push(ParsedRangeQuery {
                prefix: segments[..pos].to_vec(),
                field_name,
                start,
                end,
            });
        }
    }
    out
}

fn prefix_matches_scope(scope_logical_path: &str, prefix: &[&str]) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let scope_segs: Vec<&str> = scope_logical_path
        .split('.')
        .filter(|s| !s.is_empty())
        .collect();
    let Some(last_prefix) = prefix.last() else {
        return true;
    };
    let Some(last_scope) = scope_segs.last() else {
        return false;
    };
    if last_prefix != last_scope {
        return false;
    }
    let mut cursor = 0usize;
    let haystack = &scope_segs[..scope_segs.len() - 1];
    for &needle in &prefix[..prefix.len() - 1] {
        let Some(offset) = haystack[cursor..].iter().position(|seg| *seg == needle) else {
            return false;
        };
        cursor += offset + 1;
    }
    true
}

fn find_direct_path_omitted_node(tree: &SyntaxTree, stripped: &str) -> Option<NodeId> {
    tree.omitted_ranges()
        .into_iter()
        .filter(|n| {
            let full = tree.node_path(n.id);
            stripped
                .strip_prefix(&full)
                .is_some_and(|rest| rest.starts_with('.'))
                && can_expand_omitted_range(tree, n.id)
        })
        .max_by_key(|n| (n.depth, n.id.0))
        .map(|n| n.id)
}

fn find_range_query_candidate(
    tree: &SyntaxTree,
    stripped: &str,
    locked_scope: Option<NodeId>,
) -> Option<(NodeId, NodeId)> {
    let candidates = parse_range_queries(stripped);
    let omitted = tree.omitted_ranges();
    for query in candidates {
        for node in &omitted {
            if node.name() != query.field_name || !can_expand_omitted_range(tree, node.id) {
                continue;
            }
            let SyntaxValue::OmittedRange {
                start_index,
                end_index,
                ..
            } = node.value
            else {
                continue;
            };
            if start_index >= query.end || query.start >= end_index {
                continue;
            }
            let Some((scope_id, _)) = enclosing_table_scope(tree, node.id) else {
                continue;
            };
            if locked_scope.is_some_and(|locked| locked != scope_id) {
                continue;
            }
            let scope_path = tree.logical_node_path(scope_id);
            if prefix_matches_scope(&scope_path, &query.prefix) {
                return Some((scope_id, node.id));
            }
        }
    }
    None
}

/// Return true if `query` refers to an entry or range inside an unexpanded MP4 [`SyntaxValue::OmittedRange`].
pub fn can_expand_omitted_ranges_for_path(tree: &SyntaxTree, query: &str) -> bool {
    let stripped = strip_root_prefix(tree, query);
    if stripped.is_empty() {
        return false;
    }
    find_direct_path_omitted_node(tree, stripped).is_some()
        || find_range_query_candidate(tree, stripped, None).is_some()
}

/// Expand unexpanded MP4 [`SyntaxValue::OmittedRange`] nodes matching either a full tree path
/// prefix or a logical entry index / range query (e.g. `"ctts.entries[16242]"` or
/// `"ctts.entries[16192..16243]"`).
pub fn expand_omitted_ranges_for_path(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    query: &str,
    page_size: usize,
) -> bool {
    let stripped = strip_root_prefix(tree, query).to_owned();
    if stripped.is_empty() {
        return false;
    }
    let page = page_size.max(1);
    let mut expanded_any = false;
    let mut leaf_expansions = 0usize;
    let mut locked_scope: Option<NodeId> = None;

    for _ in 0..MAX_PATH_EXPANSIONS {
        let next = if let Some(node_id) = find_direct_path_omitted_node(tree, &stripped) {
            Some(node_id)
        } else if let Some((scope_id, node_id)) =
            find_range_query_candidate(tree, &stripped, locked_scope)
        {
            locked_scope = Some(scope_id);
            Some(node_id)
        } else {
            None
        };
        let Some(node_id) = next else {
            break;
        };
        let is_leaf = match tree.get(node_id).map(|n| n.value.clone()) {
            Some(SyntaxValue::OmittedRange {
                start_index,
                end_index,
                ..
            }) => end_index.saturating_sub(start_index) as usize <= page,
            _ => false,
        };
        if is_leaf {
            if leaf_expansions >= MAX_LEAF_EXPANSIONS {
                break;
            }
            leaf_expansions += 1;
        }
        if !expand_omitted_range(tree, raw_bytes, node_id, page) {
            break;
        }
        expanded_any = true;
    }
    expanded_any
}

/// Return true if a logical entry or range query refers to entries that are already materialized
/// in `tree` (with no overlapping unexpanded omitted ranges left in the matching table scope).
pub fn omitted_range_target_already_materialized(tree: &SyntaxTree, query: &str) -> bool {
    let stripped = strip_root_prefix(tree, query);
    if stripped.is_empty() {
        return false;
    }
    if tree.find_by_path(stripped).is_some() {
        return true;
    }
    let omitted = tree.omitted_ranges();
    for cand in parse_range_queries(stripped) {
        let mut matched_scope: Option<NodeId> = None;
        let mut found_in_range = false;
        for node in &tree.nodes {
            if node.name() != cand.field_name
                || matches!(node.value, SyntaxValue::OmittedRange { .. })
            {
                continue;
            }
            let Some(idx) = node.index else {
                continue;
            };
            if idx < cand.start || idx >= cand.end {
                continue;
            }
            let Some((scope_id, _)) = enclosing_table_scope(tree, node.id) else {
                continue;
            };
            let scope_path = tree.logical_node_path(scope_id);
            if prefix_matches_scope(&scope_path, &cand.prefix) {
                matched_scope = Some(scope_id);
                found_in_range = true;
                break;
            }
        }
        if found_in_range && let Some(scope_id) = matched_scope {
            let has_overlap = omitted.iter().any(|n| {
                n.name() == cand.field_name
                    && enclosing_table_scope(tree, n.id).is_some_and(|(sid, _)| sid == scope_id)
                    && matches!(
                        n.value,
                        SyntaxValue::OmittedRange {
                            start_index,
                            end_index,
                            ..
                        } if start_index < cand.end && cand.start < end_index
                    )
            });
            if !has_overlap {
                return true;
            }
        }
    }
    false
}
