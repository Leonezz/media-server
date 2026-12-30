//! Join an indexed unit's contextual syntax to the record that owns its bytes.
//! Only the indicated branch is replaced. Container nodes, unrelated samples
//! and the original coordinate system survive each new page.
use wire_codec::{Graft, NodeId, SyntaxValue};

use super::{DecodeState, ExpansionError, InspectMessage, InspectView, UnitOutcome, UnitPages};
use crate::{AnalysisSession, ByteBacking, EntityAnchor, SubUnitId};

/// How much of the original syntax the contextual reader owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitScope {
    /// Independently parsed headers and siblings remain authoritative.
    Branch,
    /// A standalone unit's entire syntax and verdict depend on history.
    Whole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitRegion {
    pub(super) scope: UnitScope,
    pub unit: SubUnitId,
    pub branch: NodeId,
    /// Start of the whole coded unit in this view, including its header.
    pub start: u32,
}

impl InspectView {
    /// Locate a known unit when a sibling record has different framing.
    /// Reject unrelated byte ranges before asking the index about ownership.
    pub fn region_for_unit(&self, session: &AnalysisSession, id: SubUnitId) -> Option<UnitRegion> {
        let unit = session.sub_unit(id)?;
        self.tree.nodes.iter().find_map(|node| {
            let root = self.tree.get(node.parent?)?;
            let range = root.span.byte_range();
            if !matches!(self.backing, ByteBacking::Reassembled { .. })
                && range.len() != unit.byte_range.len()
            {
                return None;
            }
            if let ByteBacking::StreamSlice { layer_range, .. } = &self.backing
                && range.start.checked_add(layer_range.start)? != unit.byte_range.start
            {
                return None;
            }
            self.unit_region(session, node.id).filter(|r| r.unit == id)
        })
    }

    /// Require the exact indexed range or a verified ordered list of physical
    /// fragments. Never infer an owner from the tab's last selection.
    pub fn unit_region(&self, session: &AnalysisSession, branch: NodeId) -> Option<UnitRegion> {
        let field = self.tree.get(branch)?;
        let root = self.tree.get(field.parent?)?;
        let local = root.span.byte_range();
        if local.is_empty()
            || local.end > self.raw_bytes.len()
            || root.span.start.bit != 0
            || root.span.end.bit != 0
            || field.span.wire_bits() == 0
        {
            return None;
        }
        let (kind, scope) = session.queries().inspector()?.contextual_unit(
            root,
            field,
            &self.raw_bytes[local.clone()],
        )?;
        if let ByteBacking::Reassembled {
            bytes,
            source_ranges,
        } = &self.backing
        {
            let frame = session.frame(self.source_frame?)?;
            if local != (0..bytes.len())
                || source_ranges.is_empty()
                || source_ranges.as_slice() != session.sample_ranges(frame)
            {
                return None;
            }
            let unit = frame.sub_units.iter().copied().find(|&id| {
                session
                    .sub_unit(id)
                    .is_some_and(|u| u.kind == kind && u.byte_range == frame.payload_range)
            })?;
            return Some(UnitRegion {
                unit,
                scope,
                branch,
                start: 0,
            });
        }
        let start = match &self.backing {
            ByteBacking::StreamSlice { layer_range, .. } => {
                layer_range.start.checked_add(local.start)?
            }
            ByteBacking::Transport { transport_id, .. } => {
                let wire = session.transport_event(*transport_id)?.wire.as_ref()?;
                wire.media_offset(local.end - 1)?;
                wire.media_offset(local.start)?
            }
            _ => return None,
        };
        let range = start..start.checked_add(local.len())?;
        let owner = |id| {
            session.frame(id)?.sub_units.iter().find_map(|&id| {
                let unit = session.sub_unit(id)?;
                (unit.kind == kind && unit.byte_range == range).then_some(id)
            })
        };
        let unit = self
            .tree
            .ancestors_and_self(root.id)
            .into_iter()
            .find_map(|id| self.sample_at(id))
            .or(self.source_frame)
            .and_then(owner)
            .or_else(|| {
                let packet = match session.anchor_at_offset(start)? {
                    EntityAnchor::Frame(id) => {
                        if let Some(found) = owner(id) {
                            return Some(found);
                        }
                        let frame = session.frame(id)?;
                        session.packet(*frame.packet_ids.first()?)?
                    }
                    EntityAnchor::Packet(id) => session.packet(id)?,
                    _ => return None,
                };
                packet
                    .frame_id
                    .into_iter()
                    .chain(packet.extra_frame_ids.iter().copied())
                    .find_map(owner)
            })?;
        Some(UnitRegion {
            unit,
            scope,
            branch,
            start: root.span.start.byte,
        })
    }

    pub fn has_unit_pages(&self) -> bool {
        self.unit_pages.is_some()
    }

    pub fn unit_loaded(&self, id: SubUnitId) -> bool {
        self.unit_pages
            .as_ref()
            .is_some_and(|pages| pages.by_unit.contains_key(&id))
    }

    /// Only explicitly reported inspection issues. A recovered syntax
    /// diagnostic stays on its wire node and in the aggregate summary.
    pub fn unit_error(&self, id: SubUnitId) -> Option<&InspectMessage> {
        match self.unit_pages.as_ref()?.by_unit.get(&id)? {
            UnitOutcome::Reported(issue) => Some(issue),
            UnitOutcome::Complete | UnitOutcome::SyntaxFailure => None,
        }
    }

    /// The first invalid expanded unit in source order, even if its
    /// decoder failed before consuming a single syntax field.
    pub fn first_invalid_unit(&self) -> Option<&str> {
        self.unit_pages
            .as_ref()?
            .by_unit
            .iter()
            .filter_map(|(id, outcome)| match outcome {
                UnitOutcome::Reported(InspectMessage::Invalid(message)) => {
                    Some((id.0, message.as_str()))
                }
                _ => None,
            })
            .min_by_key(|&(id, _)| id)
            .map(|(_, message)| message)
    }

    /// Build a candidate off the UI thread. A failed join leaves the original
    /// record intact. A damaged unit can still contribute its verified prefix.
    pub fn with_unit_page(
        &self,
        session: &AnalysisSession,
        region: UnitRegion,
        mut detail: InspectView,
    ) -> Result<Self, ExpansionError> {
        if self.snapshot.source_id != session.source_id
            || (self.has_unit_pages()
                && self.snapshot.revision != session.revision
                && !session.extends_revision(self.snapshot.revision))
            || !detail.belongs_to(session)
            || self.unit_region(session, region.branch) != Some(region)
        {
            return Err(ExpansionError::SourceMismatch);
        }
        let unit = session
            .sub_unit(region.unit)
            .ok_or(ExpansionError::NoMatch)?;
        let length = match (&self.backing, &detail.backing) {
            (
                ByteBacking::Reassembled { source_ranges, .. },
                ByteBacking::Reassembled {
                    source_ranges: other,
                    bytes,
                },
            ) if source_ranges == other
                && !source_ranges.is_empty()
                && detail.raw_bytes == *bytes =>
            {
                bytes.len()
            }
            (_, ByteBacking::StreamSlice { layer_range, .. })
                if unit.byte_range == *layer_range =>
            {
                layer_range.len()
            }
            _ => return Err(ExpansionError::NoMatch),
        };
        let start = region.start as usize;
        let end = start.checked_add(length).ok_or(ExpansionError::NoMatch)?;
        if unit.inspect_target != detail.target
            || detail.raw_bytes.len() != length
            || self.raw_bytes.get(start..end) != Some(&detail.raw_bytes[..])
        {
            return Err(ExpansionError::NoMatch);
        }
        // The checked unit is authoritative for shared media bytes and
        // reassembled records. Looking up the first frame at this offset
        // could select another track with an identical sample range.
        if detail
            .source_frame
            .is_some_and(|frame| frame != unit.frame_id)
        {
            return Err(ExpansionError::SourceMismatch);
        }
        detail.source_frame = Some(unit.frame_id);
        let old = &self.tree.nodes[region.branch.index()];
        let source = &detail.tree;
        let branch = source
            .nodes
            .iter()
            .find(|n| {
                n.desc == old.desc
                    && n.span.end.byte.checked_add(region.start).is_some()
                    && n.span.start.shifted_bytes(region.start) == old.span.start
                    && n.span.end.shifted_bytes(region.start) <= old.span.end
                    // A full-record wrapper can own a header followed by
                    // this branch. Reuse the inspector's exact unit binding
                    // before accepting an otherwise nested field.
                    && (n.parent == Some(NodeId(0))
                        || detail.unit_region(session, n.id).is_some_and(|r| {
                            r.unit == region.unit && r.start == 0
                        }))
            })
            .ok_or(ExpansionError::NoMatch)?;
        let mut roots = source
            .nodes
            .iter()
            .filter(|n| n.parent == Some(branch.id))
            .map(|n| n.id)
            .collect::<Vec<_>>();
        // A byte partition can own its interpretation directly or have it
        // mounted alongside an independently traced prefix. Preserve that
        // prefix and expose only new fields inside the exact raw partition.
        let raw = match branch.value {
            SyntaxValue::Group => false,
            SyntaxValue::BytesRange { start, len }
                if branch.span.end.shifted_bytes(region.start) == old.span.end
                    && branch.span.byte_range().start == start as usize
                    && branch.span.byte_range().len() == len as usize =>
            {
                true
            }
            _ => return Err(ExpansionError::NoMatch),
        };
        if raw && roots.is_empty() {
            let prefix_end = self
                .tree
                .nodes
                .iter()
                .filter(|node| {
                    node.parent == old.parent
                        && node.id != old.id
                        && node.span.start >= old.span.start
                        && node.span.end <= old.span.end
                })
                .map(|node| node.span.end)
                .max()
                .unwrap_or(old.span.start);
            roots.extend(
                source
                    .nodes
                    .iter()
                    .filter(|node| {
                        node.parent == branch.parent
                            && node.id != branch.id
                            && matches!(node.value, SyntaxValue::Group)
                            && node.span.start >= branch.span.start
                            && node.span.end <= branch.span.end
                            && node.span.start.shifted_bytes(region.start) >= prefix_end
                    })
                    .map(|node| node.id),
            );
        }
        // A failure or a budget limit can precede the first child.
        // Preserve the matching wrapper's own diagnostics and typed cause.
        if roots.is_empty()
            && branch.status == wire_codec::NodeStatus::Ok
            && detail.error_message.is_none()
            && !source.output_budget_exhausted
            && !source.omitted_child_failure
            && !source.diagnostics.iter().any(|d| d.node_id == branch.id)
        {
            return Err(ExpansionError::NoMatch);
        }
        let outcome = match detail.error_message.take() {
            Some(issue) => UnitOutcome::Reported(issue),
            None if detail.inspection_summary().decode == DecodeState::Failed => {
                UnitOutcome::SyntaxFailure
            }
            None => UnitOutcome::Complete,
        };
        let whole = if region.scope == UnitScope::Whole {
            // Only a single complete scope may replace its owner's verdict.
            let root = old.parent.ok_or(ExpansionError::NoMatch)?;
            let owner = &self.tree.nodes[root.index()];
            let extent = wire_codec::BitSpan::from_byte_range(0, length);
            let exclusive = |tree: &wire_codec::SyntaxTree, parent, child| {
                !tree
                    .nodes
                    .iter()
                    .any(|n| n.parent == Some(parent) && n.id != child)
                    && !tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == parent && !d.is_budget_notice())
            };
            if old.span != extent.shifted_bytes(region.start)
                || branch.span != extent
                || branch.parent != Some(NodeId(0))
                || owner.desc != source.nodes[0].desc
                || source.nodes[0].span != extent
                || owner.span != old.span
                || !exclusive(&self.tree, root, old.id)
                || !exclusive(source, NodeId(0), branch.id)
                || detail.has_unit_pages()
            {
                return Err(ExpansionError::NoMatch);
            }
            if root == NodeId(0) {
                if self.target != detail.target || start != 0 || end != self.raw_bytes.len() {
                    return Err(ExpansionError::NoMatch);
                }
                // The new tree accounts for the entire record, including
                // failures and budget notices that have no surviving node.
                detail.label.clone_from(&self.label);
                detail.backing.clone_from(&self.backing);
                detail.error_node = None;
                detail.unit_pages = Some(UnitPages {
                    by_unit: [(region.unit, outcome)].into(),
                    ..UnitPages::default()
                });
                return Ok(detail);
            }
            Some(root)
        } else {
            None
        };
        let mut next = self.clone();
        if let Some(root) = whole {
            next.tree.nodes[root.index()].status = source.nodes[0].status;
            if next.error_node == Some(root) {
                next.error_message = None;
                next.error_node = None;
            }
        }
        let reject = |e| ExpansionError::rejected(e, Some(region.branch));
        let ids = next.tree.clear_children(region.branch).map_err(reject)?;
        next.error_node = next
            .error_node
            .and_then(|node| ids.get(node.index()).copied().flatten());
        next.limits
            .replace(&ids, region, whole, &mut next.tree, source);
        if raw {
            // The basic read can own escapes in a header that overlaps this
            // blob. Reloading a symbols page must keep their physical offsets.
            next.tree.ebsp_escapes.clone_from(&self.tree.ebsp_escapes);
        }
        next.blocked_ranges = self
            .blocked_ranges
            .iter()
            .filter_map(|id| ids[id.index()])
            .collect();
        if let Some(transport) = &mut next.transport {
            transport.remap(&ids);
        }
        let mounted = &mut next.tree.nodes[region.branch.index()];
        mounted.value = SyntaxValue::Group;
        mounted.status = branch.status;
        next.tree
            .try_graft(
                region.branch,
                Graft::Unwrapped {
                    tree: source,
                    wrapper: branch.id,
                    roots: &roots,
                    byte_shift: region.start,
                },
            )
            .map_err(reject)?;
        // A partial decode can stop before the next independently framed
        // field. Keep those siblings in the record's original coordinates.
        // A failed zero-width read may already own the same field name.
        let stop = branch.span.end.shifted_bytes(region.start);
        if stop < old.span.end {
            let suffix = self
                .tree
                .nodes
                .iter()
                .filter(|n| n.parent == Some(region.branch) && n.span.start >= stop)
                .filter(|n| {
                    !roots.iter().any(|root| {
                        let replacement = &source.nodes[root.index()];
                        replacement.desc == n.desc && replacement.index == n.index
                    })
                })
                .map(|n| n.id)
                .collect::<Vec<_>>();
            next.tree
                .try_graft(
                    region.branch,
                    Graft::Selected {
                        tree: &self.tree,
                        roots: &suffix,
                        byte_shift: 0,
                    },
                )
                .map_err(reject)?;
        }
        next.snapshot = session.snapshot_ref();
        let pages = next.unit_pages.get_or_insert_with(|| {
            let mut record = super::RecordFailures::default();
            record.observe(&self.tree, &self.limits, 0, 0);
            UnitPages {
                record: Some(record),
                ..UnitPages::default()
            }
        });
        if let Some(record) = &mut pages.record {
            record.remap(&ids, region, old.parent);
        }
        pages.by_unit.insert(region.unit, outcome);
        Ok(next)
    }
}
