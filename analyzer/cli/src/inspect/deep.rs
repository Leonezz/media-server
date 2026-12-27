use std::collections::{BTreeMap, HashSet};

use analyzer_core::{AnalysisSession, EntityAnchor, InspectView, LineageNode};
use analyzer_playback::{UnitPageError, read_unit_page};
use serde_json::json;
use wire_codec::{BitPos, InspectFocus, SyntaxTree, SyntaxValue};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use super::tree::{Output, path_match};
use crate::ProbeError;

const MAX_UNIT_READS: usize = 32;

// One request and field path own the cache. A unit can occur in a complete
// sample and again in its own layer. Avoid replaying its reference chain.
type PageEntry = (
    analyzer_core::SubUnitId,
    Option<InspectFocus>,
    Result<InspectView, analyzer_playback::FrameError>,
);

#[derive(Default)]
pub(super) struct Pages {
    entries: Vec<PageEntry>,
    nodes: usize,
}

/// A folded range counts symbols, not group IDs. Resolve the requested
/// group through a visible sibling's schema, independently for every
/// partition. A control partition can already have the requested group
/// while a token partition in the same unit still needs a replay.
fn folded_group(tree: &SyntaxTree, path: &str) -> Option<InspectFocus> {
    if !path.contains('[') || !tree.has_omitted_ranges() {
        return None;
    }
    let folded: HashSet<_> = tree
        .omitted_ranges()
        .iter()
        .filter_map(|n| n.parent)
        .collect();
    let mut candidates = BTreeMap::new();
    for node in &tree.nodes {
        let Some(parent) = node.parent.filter(|p| folded.contains(p)) else {
            continue;
        };
        if node.index.is_none() || !matches!(node.value, SyntaxValue::Group) {
            continue;
        }
        let Some(InspectFocus::Group { scope, index }) = tree.arithmetic_group(node.id) else {
            continue;
        };
        let focus = candidates
            .entry((parent.0, node.name()))
            .or_insert_with(|| {
                let branch = tree.logical_node_path(parent);
                let index = requested_group(path, &branch, node.name())?;
                Some(InspectFocus::Group { scope, index })
            });
        if matches!(*focus, Some(InspectFocus::Group { index: n, .. }) if index == n) {
            // Already materialized in this partition. Keep checking others.
            *focus = None;
        }
    }
    candidates.into_values().flatten().next()
}

fn requested_group(path: &str, branch: &str, name: &str) -> Option<u32> {
    path.match_indices('[').find_map(|(pos, _)| {
        let (prefix, group) = path[..pos].rsplit_once('.').unwrap_or(("", &path[..pos]));
        // The initial unit tree lacks any outer frame/container prefix.
        if group != name
            || !(prefix.is_empty() || path_match(branch, prefix) || path_match(prefix, branch))
        {
            return None;
        }
        let (index, rest) = path[pos + 1..].split_once(']')?;
        if !rest.is_empty() && !rest.starts_with('.') {
            return None;
        }
        index.parse().ok()
    })
}

fn read_failure(
    out: &mut Output<'_>,
    unit: analyzer_core::SubUnitId,
    error: &analyzer_playback::FrameError,
) {
    let report =
        DiagnosticReport::capture(error).with_fallback(error.diagnostic_or("probe.inspect_unit"));
    out.report
        .partial(json!({"code":"unit_read_failed","unit_id":unit,
        "record":error.frame_id(),"stage":error.stage(),"reason":report.code()}));
}

pub(super) fn load(
    pages: &mut Pages,
    s: &AnalysisSession,
    anchor: EntityAnchor,
    node: &LineageNode,
    view: &mut InspectView,
    focus: Option<BitPos>,
    out: &mut Output<'_>,
) -> Result<(), ProbeError> {
    let playback = analyzer_decode::playback();
    let selected = match anchor {
        EntityAnchor::SubUnit(id) => Some(id),
        _ => node.sub_unit_id,
    };
    let mut units = Vec::new();
    for field in &view.tree.nodes {
        let Some(region) = view.unit_region(s, field.id) else {
            continue;
        };
        if selected.is_some_and(|id| id != region.unit)
            || units.contains(&region.unit)
            || playback.unit_inspector(s, region.unit).is_none()
        {
            continue;
        }
        if let Some(pos) = focus
            && !field
                .parent
                .and_then(|id| view.tree.get(id))
                .is_some_and(|n| n.span.contains_bit(pos))
        {
            continue;
        }
        if units.len() >= MAX_UNIT_READS {
            out.report
                .partial(json!({"code":"unit_budget_exceeded","limit":MAX_UNIT_READS}));
            break;
        }
        units.push(region.unit);
    }
    // Re-resolve each branch after grafting. Node IDs are arena-local and
    // may have changed when the preceding page was mounted.
    for unit in units {
        let Some(region) = view.region_for_unit(s, unit) else {
            out.report
                .partial(json!({"code":"unit_region_missing","unit_id":unit}));
            continue;
        };
        let Some(reader) = playback.unit_inspector(s, unit) else {
            continue;
        };
        let local = focus
            .and_then(|p| p.byte.checked_sub(region.start))
            .map(|v| InspectFocus::Byte(v as usize));
        let cached = pages
            .entries
            .iter()
            .find(|(id, at, _)| *id == unit && *at == local);
        if cached.is_none() && out.attempted >= MAX_UNIT_READS {
            out.report
                .partial(json!({"code":"unit_budget_exceeded","limit":MAX_UNIT_READS}));
            break;
        }
        let cached = cached.map(|(_, _, result)| result.clone());
        let page = read_unit_page(
            s,
            view,
            region,
            |session, sub, focus, cancelled| {
                if let Some(result) = cached {
                    return result;
                }
                out.attempted += 1;
                let mut detail = reader(session, sub, focus, cancelled);
                if focus.is_none()
                    && let Ok(initial) = &detail
                    && initial.error_message.is_none()
                    && let Some(group) = out
                        .request
                        .path
                        .as_deref()
                        .and_then(|path| folded_group(&initial.tree, path))
                {
                    if out.attempted < MAX_UNIT_READS {
                        out.attempted += 1;
                        match reader(session, sub, Some(group), cancelled) {
                            Ok(page) => detail = Ok(page),
                            Err(error) => read_failure(out, unit, &error),
                        }
                    } else {
                        out.report
                            .partial(json!({"code":"unit_budget_exceeded","limit":MAX_UNIT_READS}));
                    }
                }
                if let Ok(detail) = &detail {
                    if pages.nodes + detail.tree.nodes.len() > SyntaxTree::MAX_NODES {
                        pages.entries.clear();
                        pages.nodes = 0;
                    }
                    pages.nodes += detail.tree.nodes.len();
                }
                pages.entries.push((unit, local, detail.clone()));
                detail
            },
            local,
            &mut || false,
        );
        match page {
            Ok(Some(page)) => {
                if let Some(issue) = page.unit_error(unit) {
                    let diagnostic = match issue {
                        analyzer_core::InspectMessage::Invalid(_) => {
                            json!({"code":"corrupted","unit_id":unit})
                        }
                        analyzer_core::InspectMessage::Unsupported { cause, .. } => {
                            json!({"code":"unsupported_configuration","unit_id":unit,"cause":cause.code()})
                        }
                    };
                    out.report.partial(diagnostic);
                }
                *view = page;
            }
            Ok(None) => return Err(ProbeError::Unavailable("unit inspection cancelled")),
            Err(UnitPageError::Read(error)) => read_failure(out, unit, &error),
            Err(UnitPageError::Expand(error)) => {
                let report = DiagnosticReport::capture(&error)
                    .with_fallback(error.diagnostic_or("probe.attach_unit"));
                out.report.partial(
                    json!({"code":"unit_attach_failed","unit_id":unit,"reason":report.code()}),
                );
            }
        }
    }
    Ok(())
}
