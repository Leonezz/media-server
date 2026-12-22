use analyzer_core::{AnalysisSession, EntityAnchor, InspectView, LineageNode};
use analyzer_playback::{UnitPageError, read_unit_page};
use serde_json::json;
use wire_codec::{BitPos, InspectFocus, SyntaxTree};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use super::tree::Output;
use crate::ProbeError;

const MAX_UNIT_READS: usize = 32;

// One request owns the cache. The same unit can occur inside a complete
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
                let detail = reader(session, sub, focus, cancelled);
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
                if page.unit_error(unit).is_some() {
                    out.report
                        .partial(json!({"code":"corrupted","unit_id":unit}));
                }
                *view = page;
            }
            Ok(None) => return Err(ProbeError::Unavailable("unit inspection cancelled")),
            Err(UnitPageError::Read(error)) => {
                let report = DiagnosticReport::capture(&error)
                    .with_fallback(error.diagnostic_or("probe.inspect_unit"));
                out.report
                    .partial(json!({"code":"unit_read_failed","unit_id":unit,
                    "record":error.frame_id(),"stage":error.stage(),"reason":report.code()}));
            }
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
