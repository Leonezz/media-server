//! Bounded MP4 box inspection and lazy expansion of omitted sample-table ranges.
//!
//! Expansion is split into a pure plan and a commit. [`can_expand_omitted_range`] and
//! [`expand_omitted_range`] share the same structural checks. The actual cost of a leaf is
//! known after decoding. Every write goes through [`SyntaxTree::try_graft`], which enforces the
//! same output budgets as the initial inspection.
//!
//! Path queries (`"ctts.entries[16242]"`, `"tracks[1]...stsz.entry_size[10..20].x"`) are
//! resolved by one resolver, [`resolve_table_query`], shared by expansion and by callers that
//! need to know whether a target is already materialized.

use std::{borrow::Cow, num::NonZeroUsize, ops::Range};

use bytes::Bytes;
use wire_codec::{
    BitCoding, BitPos, BitSpan, DEFAULT_TABLE_INLINE_LIMIT, FieldDescriptor, Graft, GraftError,
    InspectOptions, InspectReport, NodeId, NodeStatus, PendingNode, SyntaxTree, SyntaxValue,
    TableSelection, TableWindow, WireInspect, WireInspectWith,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    boxes::{
        ChunkOffsetBox, CompactSampleSizeBox, CompositionOffsetBox, EditListBox,
        SampleAuxiliaryInformationOffsetsBox, SampleAuxiliaryInformationSizesBox,
        SampleDependencyTypeBox, SampleSizeBox, SampleToChunkBox, SampleToGroupBox,
        SegmentIndexBox, SyncSampleBox, TimeToSampleBox, TrackFragmentRandomAccessBox, TrackRunBox,
    },
    errors::Mp4FormatError,
    mp4_box::Mp4Box,
};

/// Default lazy expansion page, equal to the number of entries shown inline initially.
pub const DEFAULT_PAGE_SIZE: NonZeroUsize = match NonZeroUsize::new(DEFAULT_TABLE_INLINE_LIMIT) {
    Some(page) => page,
    None => panic!("DEFAULT_TABLE_INLINE_LIMIT must be non-zero"),
};

/// Leaf pages one path query may materialize. Larger ranges are rejected up front.
const MAX_QUERY_PAGES: usize = 16;
/// Upper bound on split and materialize steps for one byte or path drill-down.
const MAX_DRILL_STEPS: usize = 128;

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
    Saiz,
    Saio,
}

type SliceInspection = (SyntaxTree, Result<(), Mp4FormatError>);

fn split_report<T>(report: InspectReport<T, Mp4FormatError>) -> SliceInspection {
    (report.tree, report.parsed.map(drop))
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
            "saiz" => Self::Saiz,
            "saio" => Self::Saio,
            _ => return None,
        })
    }

    /// Re-inspect one table box. The tree is returned even when parsing fails, so a valid
    /// prefix before a malformed tail can still be materialized.
    fn inspect_slice(
        self,
        slice: Bytes,
        options: InspectOptions,
        is_co64: bool,
    ) -> SliceInspection {
        match self {
            Self::Stts => split_report(TimeToSampleBox::inspect_bytes_with_options(slice, options)),
            Self::Ctts => split_report(CompositionOffsetBox::inspect_bytes_with_options(
                slice, options,
            )),
            Self::Stsc => {
                split_report(SampleToChunkBox::inspect_bytes_with_options(slice, options))
            }
            Self::Stsz => split_report(SampleSizeBox::inspect_bytes_with_options(slice, options)),
            Self::Stz2 => split_report(CompactSampleSizeBox::inspect_bytes_with_options(
                slice, options,
            )),
            Self::ChunkOffset => split_report(ChunkOffsetBox::inspect_bytes_with_options(
                slice, is_co64, options,
            )),
            Self::Stss => split_report(SyncSampleBox::inspect_bytes_with_options(slice, options)),
            Self::Sdtp => split_report(SampleDependencyTypeBox::inspect_bytes_with_options(
                slice, options,
            )),
            Self::Sbgp => {
                split_report(SampleToGroupBox::inspect_bytes_with_options(slice, options))
            }
            Self::Trun => split_report(TrackRunBox::inspect_bytes_with_options(slice, options)),
            Self::Elst => split_report(EditListBox::inspect_bytes_with_options(slice, options)),
            Self::Sidx => split_report(SegmentIndexBox::inspect_bytes_with_options(slice, options)),
            Self::Tfra => split_report(TrackFragmentRandomAccessBox::inspect_bytes_with_options(
                slice, options,
            )),
            Self::Saiz => split_report(
                SampleAuxiliaryInformationSizesBox::inspect_bytes_with_options(slice, options),
            ),
            Self::Saio => split_report(
                SampleAuxiliaryInformationOffsetsBox::inspect_bytes_with_options(slice, options),
            ),
        }
    }
}

/// Inspect a top-level MP4 box with custom bounded-table [`InspectOptions`].
pub fn inspect_box_with_options(
    bytes: Bytes,
    options: InspectOptions,
) -> InspectReport<Mp4Box, Mp4FormatError> {
    <Mp4Box as WireInspect>::inspect_bytes_with_options(bytes, options)
}

/// Inspect a top-level MP4 box, materializing the `page_size`-aligned table page covering `byte_offset`.
pub fn inspect_box_for_byte(
    bytes: Bytes,
    byte_offset: usize,
    page_size: NonZeroUsize,
) -> InspectReport<Mp4Box, Mp4FormatError> {
    let options = InspectOptions::default().with_table_selection(TableSelection::containing_byte(
        byte_offset,
        page_size.get(),
    ));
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

/// Why an omitted range could not be expanded. The tree is unchanged in every case.
#[derive(Debug, thiserror::Error)]
pub enum ExpandError {
    #[error("node is not an unexpanded omitted table range")]
    NotExpandable,
    #[error("omitted range lies outside the inspected bytes")]
    OutOfBounds,
    #[error("omitted range span is not a whole multiple of its entry count")]
    IrregularStride,
    #[error("omitted range is not inside a known MP4 sample table")]
    UnknownTable,
    #[error("re-inspecting the table did not materialize entries {start}..{end}")]
    WindowIncomplete {
        start: u32,
        end: u32,
        #[source]
        source: Option<Mp4FormatError>,
    },
    #[error("expansion rejected by the syntax tree budget")]
    Graft {
        node: NodeId,
        #[source]
        source: GraftError,
    },
}

impl Diagnostic for ExpandError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::NotExpandable => reason!("mp4.expand.not_expandable"),
            Self::OutOfBounds => reason!("mp4.expand.out_of_bounds"),
            Self::IrregularStride => reason!("mp4.expand.irregular_stride"),
            Self::UnknownTable => reason!("mp4.expand.unknown_table"),
            Self::WindowIncomplete { start, end, source } => {
                if let Some(reason) = source.as_ref().and_then(Diagnostic::diagnostic) {
                    return Some(reason);
                }
                reason!("mp4.expand.window_incomplete", start = *start, end = *end)
            }
            Self::Graft { source, .. } => return source.diagnostic(),
        })
    }
}

/// What one successful expansion step added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandOutcome {
    /// The range was split into smaller omitted groups.
    Split { groups: usize },
    /// The entries of a leaf range were materialized.
    Materialized { entries: usize },
}

struct Materialize {
    kind: Mp4TableKind,
    desc: &'static FieldDescriptor,
    table: Range<usize>,
    entries_start_rel: usize,
    is_co64: bool,
    start: u32,
    end: u32,
}

enum Plan {
    Split(Vec<PendingNode>),
    Materialize(Materialize),
}

fn child_index(tree: &SyntaxTree) -> Vec<Vec<NodeId>> {
    let mut children = vec![Vec::new(); tree.nodes.len()];
    for n in &tree.nodes {
        if let Some(p) = n.parent
            && let Some(list) = children.get_mut(p.index())
        {
            list.push(n.id);
        }
    }
    children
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

/// The table box scope (`ctts`, `stsz`, `truns[1]`, ...) owning `node_id`, skipping
/// omitted-range wrappers. Useful for qualified navigation hints.
pub fn table_scope_of(tree: &SyntaxTree, node_id: NodeId) -> Option<NodeId> {
    enclosing_table_scope(tree, node_id).map(|(id, _)| id)
}

fn child_named<'t>(
    tree: &'t SyntaxTree,
    parent: NodeId,
    name: &str,
) -> Option<&'t wire_codec::SyntaxNode> {
    tree.nodes
        .iter()
        .find(|n| n.parent == Some(parent) && n.name() == name)
}

fn uint_child(tree: &SyntaxTree, parent: NodeId, name: &str) -> Option<u64> {
    match child_named(tree, parent, name)?.value {
        SyntaxValue::UInt(v) => Some(v),
        _ => None,
    }
}

/// The box that contains a table scope: `(child_box | mp4_box) > box_payload > <table>`.
fn enclosing_box(tree: &SyntaxTree, table_scope: NodeId) -> Option<NodeId> {
    let payload = tree
        .get(tree.get(table_scope)?.parent?)
        .filter(|n| n.name() == "box_payload")?;
    tree.get(payload.parent?)
        .filter(|n| matches!(n.name(), "child_box" | "mp4_box"))
        .map(|n| n.id)
}

/// Byte range of the whole table payload as declared by its box header.
///
/// A failed table scope only extends to its first bad entry, while the table parser checks
/// `count * stride` against the declared payload before reading entries. Re-inspection must
/// therefore use the declared size, read back from the same `box_header` fields the parser
/// used, clamped to the inspected bytes.
fn declared_table_range(tree: &SyntaxTree, table_scope: NodeId, raw_len: usize) -> Range<usize> {
    let scope = &tree.nodes[table_scope.index()];
    let span = scope.span.byte_range();
    if scope.parent.is_none() {
        return span.start..raw_len;
    }
    let Some(enclosing) = enclosing_box(tree, table_scope) else {
        return span.start..span.end.min(raw_len);
    };
    let box_start = tree.nodes[enclosing.index()].span.byte_range().start;
    let end = child_named(tree, enclosing, "box_header").and_then(|header| {
        let total = match uint_child(tree, header.id, "size")? {
            0 => return Some(raw_len),
            1 => uint_child(tree, header.id, "largesize")?,
            n => n,
        };
        Some(box_start.saturating_add(usize::try_from(total).unwrap_or(usize::MAX)))
    });
    span.start..end.unwrap_or(span.end).min(raw_len)
}

fn is_co64_scope(tree: &SyntaxTree, table_scope: NodeId, stride_bits: u64) -> bool {
    enclosing_box(tree, table_scope)
        .and_then(|id| {
            tree.nodes[id.index()]
                .meaning
                .as_deref()
                .map(|m| m == "co64")
        })
        .unwrap_or(stride_bits == 64)
}

fn plan_expansion(
    tree: &SyntaxTree,
    raw_len: usize,
    node_id: NodeId,
    page: NonZeroUsize,
) -> Result<Plan, ExpandError> {
    let node = tree.get(node_id).ok_or(ExpandError::NotExpandable)?;
    let SyntaxValue::OmittedRange {
        start_index,
        end_index,
        total,
    } = node.value
    else {
        return Err(ExpandError::NotExpandable);
    };
    if start_index >= end_index || has_children(tree, node_id) {
        return Err(ExpandError::NotExpandable);
    }
    let range = node.span.byte_range();
    if range.end > raw_len {
        return Err(ExpandError::OutOfBounds);
    }
    let count = (end_index - start_index) as usize;
    let bits = node.span.wire_bits();
    if bits == 0 || !bits.is_multiple_of(count as u64) {
        return Err(ExpandError::IrregularStride);
    }
    let stride_bits = bits / count as u64;
    let (table_scope, kind) =
        enclosing_table_scope(tree, node_id).ok_or(ExpandError::UnknownTable)?;

    // Validate the leaf preconditions for every range, so splitting is only offered when
    // the resulting leaves can be materialized as well.
    let table = declared_table_range(tree, table_scope, raw_len);
    if table.start > range.start || range.end > table.end {
        return Err(ExpandError::OutOfBounds);
    }
    // Packed stz2 ranges can start halfway through a byte. Only the first
    // entry of the whole table has to be byte aligned.
    let entries_start_rel = u64::from(start_index)
        .checked_mul(stride_bits)
        .and_then(|prefix| node.span.start.to_wire_bits().checked_sub(prefix))
        .filter(|bits| bits.is_multiple_of(8))
        .and_then(|bits| usize::try_from(bits / 8).ok())
        .and_then(|abs| abs.checked_sub(table.start))
        .ok_or(ExpandError::IrregularStride)?;
    u32::try_from(table.start).map_err(|_| ExpandError::OutOfBounds)?;
    u32::try_from(table.end).map_err(|_| ExpandError::OutOfBounds)?;

    if count > page.get() {
        // A fan-out of at least two keeps `page == 1` from emitting every entry at once.
        let fan_out = page.get().max(2);
        let mut group = page.get();
        while count.div_ceil(group) > fan_out {
            group = group.saturating_mul(fan_out);
        }
        let mut groups = Vec::with_capacity(count.div_ceil(group));
        let mut offset = 0usize;
        while offset < count {
            let len = group.min(count - offset);
            let g_start = start_index + offset as u32;
            let g_end = g_start + len as u32;
            let at = |idx: usize| {
                let bits = node.span.start.to_wire_bits() + idx as u64 * stride_bits;
                BitPos::new((bits / 8) as u32, (bits % 8) as u8)
            };
            groups.push(PendingNode {
                desc: node.desc,
                index: None,
                span: BitSpan {
                    start: at(offset),
                    end: at(offset + len),
                    effective_bits: u32::try_from(len as u64 * stride_bits).unwrap_or(u32::MAX),
                    bit_order: node.span.bit_order,
                },
                coding: BitCoding::Group,
                value: SyntaxValue::OmittedRange {
                    start_index: g_start,
                    end_index: g_end,
                    total,
                },
                meaning: Some(Cow::Owned(format!(
                    "{len} entries ({g_start}..{g_end} of {total})"
                ))),
                status: NodeStatus::Ok,
            });
            offset += len;
        }
        return Ok(Plan::Split(groups));
    }

    Ok(Plan::Materialize(Materialize {
        kind,
        desc: node.desc,
        is_co64: kind == Mp4TableKind::ChunkOffset && is_co64_scope(tree, table_scope, stride_bits),
        table,
        entries_start_rel,
        start: start_index,
        end: end_index,
    }))
}

/// Entry roots for `[start, end)` in a re-inspected table tree, one per index, all valid.
fn window_roots(
    sub: &SyntaxTree,
    desc: &'static FieldDescriptor,
    start: u32,
    end: u32,
) -> Vec<NodeId> {
    // A caller-selected page can be larger than the entire inspection budget.
    if (end - start) as usize > sub.nodes.len() {
        return Vec::new();
    }
    let mut seen = vec![false; (end - start) as usize];
    let mut roots = Vec::with_capacity(seen.len());
    for n in &sub.nodes {
        if n.parent != Some(NodeId(0))
            || !std::ptr::eq(n.desc, desc)
            || matches!(n.value, SyntaxValue::OmittedRange { .. })
            || n.status != NodeStatus::Ok
        {
            continue;
        }
        let Some(idx) = n.index.filter(|i| (start..end).contains(i)) else {
            continue;
        };
        let slot = &mut seen[(idx - start) as usize];
        if !std::mem::replace(slot, true) {
            roots.push(n.id);
        }
    }
    roots
}

/// True if `node_id` is an unexpanded omitted range whose expansion can be planned.
pub fn can_expand_omitted_range(tree: &SyntaxTree, raw_bytes: &Bytes, node_id: NodeId) -> bool {
    plan_expansion(tree, raw_bytes.len(), node_id, DEFAULT_PAGE_SIZE).is_ok()
}

/// Expand one omitted range in place by one step.
///
/// Ranges larger than `page` are split into at most `max(page, 2)` balanced groups without
/// re-parsing. Smaller ranges re-inspect their table box and graft the materialized entries,
/// with original indices and shifted spans, beneath `node_id`.
pub fn expand_omitted_range(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    node_id: NodeId,
    page: NonZeroUsize,
) -> Result<ExpandOutcome, ExpandError> {
    let rejected = |source| ExpandError::Graft {
        node: node_id,
        source,
    };
    match plan_expansion(tree, raw_bytes.len(), node_id, page)? {
        Plan::Split(groups) => {
            tree.try_graft(node_id, Graft::Nodes(&groups))
                .map_err(rejected)?;
            Ok(ExpandOutcome::Split {
                groups: groups.len(),
            })
        }
        Plan::Materialize(m) => {
            let window = TableWindow::new(m.start as usize, m.end as usize);
            let options = InspectOptions::default()
                .with_table_selection(TableSelection::window_at(m.entries_start_rel, window));
            let (sub, parsed) =
                m.kind
                    .inspect_slice(raw_bytes.slice(m.table.clone()), options, m.is_co64);
            let roots = window_roots(&sub, m.desc, m.start, m.end);
            if roots.len() != window.len() {
                return Err(ExpandError::WindowIncomplete {
                    start: m.start,
                    end: m.end,
                    source: parsed.err(),
                });
            }
            // Checked by `plan_expansion`.
            let byte_shift = m.table.start as u32;
            tree.try_graft(
                node_id,
                Graft::Selected {
                    tree: &sub,
                    roots: &roots,
                    byte_shift,
                },
            )
            .map_err(rejected)?;
            Ok(ExpandOutcome::Materialized {
                entries: roots.len(),
            })
        }
    }
}

fn deepest_expandable_at(tree: &SyntaxTree, raw_len: usize, byte_offset: usize) -> Option<NodeId> {
    tree.omitted_ranges()
        .into_iter()
        .filter(|n| {
            n.span.byte_range().contains(&byte_offset)
                && plan_expansion(tree, raw_len, n.id, DEFAULT_PAGE_SIZE).is_ok()
        })
        .max_by_key(|n| (n.depth, n.id.0))
        .map(|n| n.id)
}

/// True if an expandable omitted range covers `byte_offset`.
pub fn can_expand_omitted_ranges_for_byte(
    tree: &SyntaxTree,
    raw_bytes: &Bytes,
    byte_offset: usize,
) -> bool {
    deepest_expandable_at(tree, raw_bytes.len(), byte_offset).is_some()
}

/// Drill through nested omitted ranges until the entry covering `byte_offset` is materialized.
///
/// Returns `Ok(false)` when no omitted range covers the byte.
pub fn expand_omitted_ranges_for_byte(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    byte_offset: usize,
    page: NonZeroUsize,
) -> Result<bool, ExpandError> {
    let mut expanded = false;
    for _ in 0..MAX_DRILL_STEPS {
        let Some(node_id) = deepest_expandable_at(tree, raw_bytes.len(), byte_offset) else {
            break;
        };
        expand_omitted_range(tree, raw_bytes, node_id, page)?;
        expanded = true;
    }
    Ok(expanded)
}

/// A path query resolved against exactly one table scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableQuery {
    /// The table box scope that owns the entries.
    pub scope: NodeId,
    /// Requested entry indices.
    pub entries: Range<u32>,
    /// Unexpanded omitted ranges overlapping `entries`. Empty when the target is materialized.
    pub pending: Vec<NodeId>,
}

impl TableQuery {
    #[inline]
    pub fn is_materialized(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Why a path does not resolve to table entries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TableQueryError {
    #[error("path does not name an entry of an MP4 sample table")]
    NotATableQuery,
    #[error("path matches several sample tables; qualify it with one of: {}", candidates.join(", "))]
    Ambiguous { candidates: Vec<String> },
    #[error("entries {start}..{end} exceed the table length {total}")]
    OutOfRange { start: u32, end: u32, total: u32 },
    #[error("entry {index} was not decoded because the table failed before it")]
    Unavailable { index: u32 },
    #[error("entry {index} has no field '{field}'")]
    MissingField { index: u32, field: String },
}

impl Diagnostic for TableQueryError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::NotATableQuery => reason!("mp4.query.not_a_table_query"),
            Self::Ambiguous { candidates } => {
                reason!("mp4.query.ambiguous", candidates = candidates.len())
            }
            Self::OutOfRange { start, end, total } => reason!(
                "mp4.query.out_of_range",
                start = *start,
                end = *end,
                total = *total
            ),
            Self::Unavailable { index } => reason!("mp4.query.unavailable", index = *index),
            Self::MissingField { index, .. } => reason!("mp4.query.missing_field", index = *index),
        })
    }
}

/// Why a path query could not be fully materialized.
#[derive(Debug, thiserror::Error)]
pub enum PathExpandError {
    #[error(transparent)]
    Query(#[from] TableQueryError),
    #[error("requested {requested} entries; at most {max} can be expanded at once")]
    RangeTooLarge { requested: usize, max: usize },
    #[error(transparent)]
    Expand(#[from] ExpandError),
    #[error("path expansion did not converge")]
    StepLimit,
}

impl Diagnostic for PathExpandError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Query(err) => err.diagnostic(),
            Self::RangeTooLarge { requested, max } => Some(reason!(
                "mp4.expand.range_too_large",
                requested = *requested,
                max = *max
            )),
            Self::Expand(err) => err.diagnostic(),
            Self::StepLimit => Some(reason!("mp4.expand.step_limit")),
        }
    }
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
        Some((name, idx, idx.checked_add(1)?))
    }
}

/// Lazy expansion wrappers appear as `name[a..b]` in canonical paths but not logical ones.
fn is_range_wrapper(seg: &str) -> bool {
    seg.contains("..") && parse_bracket_segment(seg).is_some()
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

/// `prefix` must end at the scope and appear, in order, along its logical path.
fn prefix_matches_scope(scope_logical_path: &str, prefix: &[&str]) -> bool {
    let Some((last_prefix, rest)) = prefix.split_last() else {
        return true;
    };
    let scope_segs = split_path_segments(scope_logical_path);
    let Some((last_scope, haystack)) = scope_segs.split_last() else {
        return false;
    };
    if last_prefix != last_scope {
        return false;
    }
    let mut cursor = 0usize;
    for needle in rest {
        let Some(offset) = haystack[cursor..].iter().position(|seg| seg == needle) else {
            return false;
        };
        cursor += offset + 1;
    }
    true
}

fn is_entry_like(n: &wire_codec::SyntaxNode) -> bool {
    n.index.is_some() || matches!(n.value, SyntaxValue::OmittedRange { .. })
}

fn matching_scopes(tree: &SyntaxTree, field: &str, prefix: &[&str]) -> Vec<NodeId> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for n in &tree.nodes {
        if n.name() != field || !is_entry_like(n) {
            continue;
        }
        let Some((scope, _)) = enclosing_table_scope(tree, n.id) else {
            continue;
        };
        if seen.contains(&scope) {
            continue;
        }
        seen.push(scope);
        if prefix_matches_scope(&tree.logical_node_path(scope), prefix) {
            out.push(scope);
        }
    }
    out
}

/// Declared entry count of `field` in `scope`: the omitted-range total, or one past the
/// highest materialized index when the table is fully inline.
fn table_len(tree: &SyntaxTree, scope: NodeId, field: &str) -> u32 {
    let mut len = 0u32;
    for n in &tree.nodes {
        if n.name() != field || !is_entry_like(n) {
            continue;
        }
        if enclosing_table_scope(tree, n.id).map(|(s, _)| s) != Some(scope) {
            continue;
        }
        match n.value {
            SyntaxValue::OmittedRange { total, .. } => return total,
            _ => len = len.max(n.index.map_or(0, |i| i.saturating_add(1))),
        }
    }
    len
}

fn descend(
    tree: &SyntaxTree,
    children: &[Vec<NodeId>],
    from: NodeId,
    tail: &[&str],
) -> Option<NodeId> {
    let mut cur = from;
    for seg in tail {
        cur = *children
            .get(cur.index())?
            .iter()
            .find(|&&c| tree.nodes[c.index()].display_name() == *seg)?;
    }
    (!matches!(
        tree.nodes[cur.index()].value,
        SyntaxValue::OmittedRange { .. }
    ))
    .then_some(cur)
}

fn check_query(
    tree: &SyntaxTree,
    scope: NodeId,
    field: &str,
    entries: Range<u32>,
    tail: &[&str],
) -> Result<TableQuery, TableQueryError> {
    let total = table_len(tree, scope, field);
    if entries.end > total {
        return Err(TableQueryError::OutOfRange {
            start: entries.start,
            end: entries.end,
            total,
        });
    }

    // The query may span billions of indices. Store one interval per visible
    // node, never one slot per requested index. Grafts append out of order.
    let children = child_index(tree);
    let mut intervals = Vec::new();
    for n in &tree.nodes {
        if n.name() != field
            || !is_entry_like(n)
            || enclosing_table_scope(tree, n.id).map(|(s, _)| s) != Some(scope)
        {
            continue;
        }
        let range = match n.value {
            SyntaxValue::OmittedRange {
                start_index,
                end_index,
                ..
            } if children[n.id.index()].is_empty() => start_index..end_index,
            SyntaxValue::OmittedRange { .. } => continue,
            _ => {
                let Some(idx) = n.index else { continue };
                idx..idx.saturating_add(1)
            }
        };
        if range.start < entries.end && entries.start < range.end {
            intervals.push((range, n));
        }
    }
    intervals.sort_unstable_by_key(|(range, _)| range.start);
    let mut cursor = entries.start;
    let mut pending = Vec::new();
    for (range, node) in intervals {
        if range.start > cursor {
            return Err(TableQueryError::Unavailable { index: cursor });
        }
        if matches!(node.value, SyntaxValue::OmittedRange { .. }) {
            pending.push(node.id);
        } else if !tail.is_empty() && descend(tree, &children, node.id, tail).is_none() {
            return Err(TableQueryError::MissingField {
                index: range.start,
                field: tail.join("."),
            });
        }
        cursor = cursor.max(range.end);
    }
    if cursor < entries.end {
        return Err(TableQueryError::Unavailable { index: cursor });
    }
    Ok(TableQuery {
        scope,
        entries,
        pending,
    })
}

/// Resolve a logical or canonical path naming table entries to exactly one table scope.
///
/// Accepts single indices (`ctts.entries[16242]`), half-open ranges
/// (`ctts.entries[16192..16243]`) and trailing fields (`ctts.entries[7].sample_offset`).
/// Prefix segments only need to appear in order along the table's logical path, and
/// lazy-expansion wrapper segments (`entries[64..16243]`) are ignored. A query matching more
/// than one table is rejected rather than guessed.
pub fn resolve_table_query(tree: &SyntaxTree, query: &str) -> Result<TableQuery, TableQueryError> {
    let stripped = strip_root_prefix(tree, query);
    let segments = split_path_segments(stripped);
    for (pos, seg) in segments.iter().enumerate().rev() {
        let Some((field, start, end)) = parse_bracket_segment(seg) else {
            continue;
        };
        let prefix: Vec<&str> = segments[..pos]
            .iter()
            .copied()
            .filter(|s| !is_range_wrapper(s))
            .collect();
        let mut scopes = matching_scopes(tree, field, &prefix);
        if scopes.len() > 1 {
            // Only a table long enough to hold the requested entries can be meant. This keeps
            // `stco.offsets[199]` unambiguous when other tracks have short `stco` tables.
            let fitting: Vec<NodeId> = scopes
                .iter()
                .copied()
                .filter(|&s| table_len(tree, s, field) >= end)
                .collect();
            if fitting.is_empty() {
                let max_total = scopes
                    .iter()
                    .map(|&s| table_len(tree, s, field))
                    .max()
                    .unwrap_or(0);
                return Err(TableQueryError::OutOfRange {
                    start,
                    end,
                    total: max_total,
                });
            }
            if fitting.len() == 1 {
                scopes = fitting;
            }
        }
        match scopes.as_slice() {
            [] => continue,
            [scope] => return check_query(tree, *scope, field, start..end, &segments[pos + 1..]),
            many => {
                return Err(TableQueryError::Ambiguous {
                    candidates: many.iter().map(|s| tree.logical_node_path(*s)).collect(),
                });
            }
        }
    }
    Err(TableQueryError::NotATableQuery)
}

/// True if `query` resolves to table entries that still need lazy expansion.
pub fn can_expand_omitted_ranges_for_path(tree: &SyntaxTree, query: &str) -> bool {
    resolve_table_query(tree, query).is_ok_and(|q| !q.is_materialized())
}

/// Expand omitted ranges until every entry named by `query` is materialized.
///
/// Returns the resolved query on success, so callers never treat a partially expanded target
/// as complete.
pub fn expand_omitted_ranges_for_path(
    tree: &mut SyntaxTree,
    raw_bytes: &Bytes,
    query: &str,
    page: NonZeroUsize,
) -> Result<TableQuery, PathExpandError> {
    let max = page.get().saturating_mul(MAX_QUERY_PAGES);
    let mut resolved = resolve_table_query(tree, query)?;
    let requested = resolved.entries.len();
    if requested > max {
        return Err(PathExpandError::RangeTooLarge { requested, max });
    }
    for _ in 0..MAX_DRILL_STEPS {
        let Some(&next) = resolved.pending.first() else {
            return Ok(resolved);
        };
        expand_omitted_range(tree, raw_bytes, next, page)?;
        resolved = resolve_table_query(tree, query)?;
    }
    Err(PathExpandError::StepLimit)
}
