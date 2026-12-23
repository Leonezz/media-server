use analyzer_app::{ByteDomain, SessionState};
use analyzer_core::{ByteBacking, EntityAnchor as Anchor, InspectView};
use analyzer_tui::Replay;

use super::{Result, Step};

fn selector(tab: &SessionState, anchor: Anchor) -> Result<Step> {
    let s = &tab.session;
    let inspect = Step::new("inspect");
    let missing = "No matching indexed syntax layer";
    Ok(match anchor {
        Anchor::Frame(id) => inspect.arg("record", id.0),
        Anchor::SubUnit(id) => {
            let frame = s.sub_unit(id).ok_or(missing)?.frame_id;
            let index = s
                .frame(frame)
                .ok_or(missing)?
                .sub_units
                .iter()
                .position(|&candidate| candidate == id)
                .ok_or(missing)?;
            inspect.arg("record", frame.0).arg("sub_unit", index)
        }
        Anchor::Packet(id) => inspect.arg("packet", id.0),
        Anchor::Signaling(id) => inspect.arg("signaling", id.0),
        Anchor::Transport(id) => inspect.arg("transport", id.0),
        Anchor::TrackConfig(id) => inspect.arg("track", id.0),
        Anchor::Issue(id) => inspect.arg("issue", id.0),
        Anchor::ContainerHeader => inspect.arg(
            "offset",
            s.container_header_range.as_ref().ok_or(missing)?.start,
        ),
        Anchor::SourceBytes(start) => inspect.arg("offset", start),
        Anchor::TrackTime { .. } => return Err("A timeline gap has no syntax to replay"),
    })
}

/// The inspected root may wrap the selected codec unit, and the user can
/// choose another sibling without changing the original navigation anchor.
/// Match the root the CLI will actually open before reusing a local offset.
fn root_layer(tab: &SessionState, view: &InspectView) -> Option<(Anchor, usize)> {
    let active = tab.selection.lineage_stack.active_node();
    let anchors = [
        Some(tab.selection.anchor),
        active.and_then(|n| n.sub_unit_id).map(Anchor::SubUnit),
        tab.inspected_packet()
            .or_else(|| active.and_then(|n| n.packet_id))
            .map(Anchor::Packet),
        tab.inspected_frame().map(Anchor::Frame),
    ];
    for anchor in anchors.into_iter().flatten() {
        let stack = tab.session.resolve_lineage(anchor);
        if let Some(index) = stack.slots.iter().position(|slot| {
            slot.active_node().is_some_and(|node| {
                node.target == view.target && node.backing == view.backing
                    && !matches!(anchor, Anchor::SubUnit(id) if node.sub_unit_id.is_some_and(|unit| unit != id))
            })
        }) {
            return Some((anchor, index));
        }
    }
    None
}

fn coordinate(
    tab: &SessionState,
    view: &InspectView,
    mut step: Step,
    local: usize,
) -> Result<Step> {
    if local >= view.raw_bytes.len() {
        return Err("The selected byte is outside this layer");
    }
    let source_anchor = step.options.contains_key("offset");
    if source_anchor
        || tab
            .byte_domain
            .is_some_and(|domain| domain != ByteDomain::Local)
    {
        let projection = tab.byte_projection(view);
        if let Some(offset) = projection.to_display(local) {
            match projection.domain {
                ByteDomain::Media if view.backing.local_byte(offset) == Some(local) => {
                    return Ok(step.arg("offset", offset).arg("domain", "media"));
                }
                ByteDomain::Received | ByteDomain::Sent => {
                    if let ByteBacking::Transport { transport_id, .. } = &view.backing
                        && let Some(direction) = projection.domain.direction()
                        && tab.session.wire_record_at(direction, offset)
                            == Some((*transport_id, local))
                    {
                        let domain = if projection.domain == ByteDomain::Received {
                            "rx"
                        } else {
                            "tx"
                        };
                        return Ok(step.arg("offset", offset).arg("domain", domain));
                    }
                }
                _ => {}
            }
        }
        if source_anchor {
            return Err("This byte has no equivalent source coordinate");
        }
        step = step.note("Uses a layer-local byte. The displayed stream has no equivalent CLI offset for this layer.");
    }
    Ok(step.arg("byte", local))
}

pub(super) fn inspect(input: &Replay<'_>) -> Result<Step> {
    let tab = input.tab;
    let anchor = tab.selection.anchor;
    if tab.attachment_depth() != 0 {
        return Ok(selector(tab, anchor)?.note(
            "Replays the parent anchor. Decoded attachments have independent local coordinates.",
        ));
    }
    let Some(view) = tab.inspect_view.as_deref() else {
        return match anchor {
            Anchor::Packet(id) => Ok(Step::row("query.packets", id.0)),
            Anchor::Transport(id) => Ok(Step::row("query.transport", id.0)),
            Anchor::Signaling(id) => Ok(Step::row("query.signaling", id.0)),
            _ => return Err("No syntax is available at this anchor"),
        }
        .map(|step| step.note("No inspectable bytes. Replays the indexed event metadata."));
    };
    let Some((root, layer)) = root_layer(tab, view) else {
        return Ok(selector(tab, anchor)?.arg("layer", "all").note(
            "Replays the anchor's layers. The selected sibling has no equivalent CLI selector.",
        ));
    };
    let mut step = selector(tab, root)?.arg("layer", layer);
    if view.has_unit_pages() {
        if !input.deep {
            return Ok(step.note("Contextual syntax requires a build with deep-analysis."));
        }
        step = step.arg("deep", true);
    }
    if let Some(pos) = input.bit {
        return Ok(coordinate(tab, view, step, pos.byte as usize)?.arg("bit", pos.bit));
    }
    if let Some(byte) = tab.selection.selected_byte_offset {
        return coordinate(tab, view, step, byte);
    }
    if let Some(node) = tab
        .selection
        .selected_node_id
        .and_then(|id| view.tree.get(id))
        && node.parent.is_some()
    {
        let path = view.tree.logical_node_path(node.id);
        if path.is_empty()
            || path.len() > 4096
            || !path
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-[]".contains(&c))
        {
            return Ok(step.note("Replays the layer. The selected field has no portable path."));
        }
        if view.table_scope(node.id).is_some() {
            step = step.arg("expand", path.clone());
        }
        step = step.arg("path", path);
    }
    Ok(step)
}
