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
struct PageEntry {
    unit: analyzer_core::SubUnitId,
    byte: Option<usize>,
    // Every local path is a suffix of the same immutable request.
    path_len: Option<usize>,
    result: Result<InspectView, analyzer_playback::FrameError>,
}

#[derive(Default)]
pub(super) struct Pages {
    entries: Vec<PageEntry>,
    nodes: usize,
}

fn budget_exceeded(out: &mut Output<'_>) {
    let diagnostic = json!({"code":"unit_budget_exceeded","limit":MAX_UNIT_READS});
    if !out.report.diagnostics.contains(&diagnostic) {
        out.report.partial(diagnostic);
    }
}

/// The same schema and index can occur at different bit positions across
/// channels. Keep the enclosing selectors when a nested table becomes
/// visible. Arithmetic ranges count symbols, so resolve those by group.
fn folded_target(
    tree: &SyntaxTree,
    path: &str,
    previous: Option<&InspectFocus>,
) -> Option<InspectFocus> {
    if !path.contains('[') {
        return None;
    }
    let ranges = tree.omitted_ranges();
    if ranges.is_empty() {
        return None;
    }
    let mut folded = HashSet::new();
    for range in ranges {
        let Some(parent) = range.parent else { continue };
        if let Some(index) = requested_group(path, &tree.logical_node_path(parent), range.name())
            && let Some(row) = range.omitted_table_row(index)
        {
            let mut rows = match previous {
                Some(InspectFocus::TableRows(outer)) => outer.to_vec(),
                _ => Vec::new(),
            };
            if !rows.contains(&row) {
                rows.push(row);
            }
            return Some(InspectFocus::TableRows(rows.into()));
        }
        folded.insert(parent);
    }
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

// Container fields can have the same name as tables in a unit. Match
// whole segments against the mounted parent before looking inside the unit.
fn unit_path<'a>(path: &'a str, parent: &str) -> Option<&'a str> {
    let mut ancestor = parent;
    while !ancestor.is_empty() {
        if path_match(ancestor, path) {
            return None;
        }
        ancestor = ancestor.rsplit_once('.').map_or("", |(prefix, _)| prefix);
    }
    for (pos, _) in path.rmatch_indices('.') {
        if path_match(parent, &path[..pos]) {
            return Some(&path[pos + 1..]);
        }
    }
    Some(path)
}

fn requested_group(path: &str, branch: &str, name: &str) -> Option<u32> {
    // Once the innermost same-name selector names a different channel,
    // never fall back to an outer table index for this branch.
    let (pos, _) = path
        .rmatch_indices('[')
        .find(|(pos, _)| path[..*pos].rsplit('.').next() == Some(name))?;
    let prefix = path[..pos]
        .rsplit_once('.')
        .map_or("", |(prefix, _)| prefix);
    if !(prefix.is_empty() || path_match(branch, prefix) || path_match(prefix, branch)) {
        return None;
    }
    let (index, rest) = path[pos + 1..].split_once(']')?;
    if !rest.is_empty() && !rest.starts_with('.') {
        return None;
    }
    index.parse().ok()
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
            budget_exceeded(out);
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
            .map(|v| v as usize);
        let path = out.request.path.as_deref().and_then(|path| {
            let parent = view.tree.get(region.branch)?.parent?;
            unit_path(path, &view.tree.logical_node_path(parent))
        });
        let path_len = path.map(str::len);
        let cached = pages
            .entries
            .iter()
            .find(|page| page.unit == unit && page.byte == local && page.path_len == path_len);
        if cached.is_none() && out.attempted >= MAX_UNIT_READS {
            budget_exceeded(out);
            break;
        }
        let cached = cached.map(|page| page.result.clone());
        let page = read_unit_page(
            s,
            view,
            region,
            |session, sub, focus, cancelled| {
                if let Some(result) = cached {
                    return result;
                }
                out.attempted += 1;
                let mut detail = reader(session, sub, focus.clone(), cancelled);
                let mut previous = focus;
                // An outer page can reveal another folded table in the
                // requested path. Bound retries even for ambiguous suffixes
                // or readers that cannot materialize the requested page.
                while local.is_none()
                    && let Ok(initial) = &detail
                    && !matches!(
                        initial.error_message,
                        Some(analyzer_core::InspectMessage::Unsupported { .. })
                    )
                    && let Some(target) =
                        path.and_then(|path| folded_target(&initial.tree, path, previous.as_ref()))
                {
                    if previous.as_ref() == Some(&target) {
                        out.report
                            .partial(json!({"code":"unit_page_incomplete","unit_id":unit}));
                        break;
                    }
                    if out.attempted >= MAX_UNIT_READS {
                        budget_exceeded(out);
                        break;
                    }
                    out.attempted += 1;
                    match reader(session, sub, Some(target.clone()), cancelled) {
                        Ok(page) => detail = Ok(page),
                        Err(error) => {
                            read_failure(out, unit, &error);
                            break;
                        }
                    }
                    if matches!(target, InspectFocus::Group { .. }) {
                        break;
                    }
                    previous = Some(target);
                }
                if let Ok(detail) = &detail {
                    if pages.nodes + detail.tree.nodes.len() > SyntaxTree::MAX_NODES {
                        pages.entries.clear();
                        pages.nodes = 0;
                    }
                    pages.nodes += detail.tree.nodes.len();
                }
                pages.entries.push(PageEntry {
                    unit,
                    byte: local,
                    path_len,
                    result: detail.clone(),
                });
                detail
            },
            local.map(InspectFocus::Byte),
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

#[cfg(test)]
mod tests {
    use super::{requested_group, unit_path};

    #[test]
    fn nested_sample_lookup_uses_the_inner_index_even_with_a_container_prefix() {
        let branch = "flac_frame.encoded.body.subframes[1].samples.residual.partitions[0]";
        let path = format!("sample[70].{branch}.sample[120].values");
        assert_eq!(requested_group(&path, branch, "sample"), Some(120));
        let other = branch.replace("subframes[1]", "subframes[0]");
        assert_eq!(requested_group(&path, &other, "sample"), None);
        let parent = "box_payload.mdat.data.sample[70].flac_frame.encoded";
        let local = unit_path(&path, parent).unwrap();
        assert_eq!(
            local,
            "body.subframes[1].samples.residual.partitions[0].sample[120].values"
        );
        assert_eq!(requested_group(local, &other, "sample"), None);
        assert_eq!(unit_path("sample[70]", parent), None);
        let parameter = format!("sample[70].{branch}.parameter");
        assert_eq!(
            requested_group(unit_path(&parameter, parent).unwrap(), branch, "sample"),
            None
        );
        assert_eq!(
            requested_group("sample[120].values", branch, "sample"),
            Some(120)
        );
        assert_eq!(requested_group("sample[120]other", branch, "sample"), None);
    }
}
