//! Join an indexed unit's contextual syntax to the record that owns its bytes.
//! Only the indicated branch is replaced. Container nodes, unrelated samples
//! and the original coordinate system survive each new page.
use wire_codec::{Graft, NodeId, SyntaxValue};

use super::{ExpansionError, InspectView};
use crate::{AnalysisSession, ByteBacking, EntityAnchor, SubUnitId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitRegion {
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
        let inspector = session.queries().inspector()?;
        self.tree.nodes.iter().find_map(|node| {
            if inspector.contextual_unit(node)? != unit.kind {
                return None;
            }
            let root = self.tree.get(node.parent?)?;
            let range = root.span.byte_range();
            if range.len() != unit.byte_range.len() {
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

    /// Only an exact indexed unit with a contiguous physical mapping can be
    /// enriched in place. Never infer an owner from the tab's last selection.
    pub fn unit_region(&self, session: &AnalysisSession, branch: NodeId) -> Option<UnitRegion> {
        let field = self.tree.get(branch)?;
        let kind = session.queries().inspector()?.contextual_unit(field)?;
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
        let frame = self
            .tree
            .ancestors_and_self(root.id)
            .into_iter()
            .find_map(|id| self.sample_at(id))
            .or_else(|| match session.anchor_at_offset(start)? {
                EntityAnchor::Frame(id) => Some(id),
                EntityAnchor::Packet(id) => session.packet(id)?.frame_id,
                _ => None,
            })?;
        let unit = session.frame(frame)?.sub_units.iter().find_map(|&id| {
            let unit = session.sub_unit(id)?;
            (unit.kind == kind && unit.byte_range == range).then_some(id)
        })?;
        Some(UnitRegion {
            unit,
            branch,
            start: root.span.start.byte,
        })
    }

    pub fn has_unit_pages(&self) -> bool {
        !self.unit_pages.is_empty()
    }

    pub fn unit_loaded(&self, id: SubUnitId) -> bool {
        self.unit_pages.contains_key(&id)
    }

    pub fn unit_error(&self, id: SubUnitId) -> Option<&str> {
        self.unit_pages.get(&id)?.as_deref()
    }

    /// Build a candidate off the UI thread. A failed join leaves the original
    /// record intact. A damaged unit can still contribute its verified prefix.
    pub fn with_unit_page(
        &self,
        session: &AnalysisSession,
        region: UnitRegion,
        detail: InspectView,
    ) -> Result<Self, ExpansionError> {
        if self.source != session.source_id
            || (self.has_unit_pages()
                && self.revision != session.revision
                && !session.extends_revision(self.revision))
            || !detail.belongs_to(session)
            || self.unit_region(session, region.branch) != Some(region)
        {
            return Err(ExpansionError::SourceMismatch);
        }
        let unit = session
            .sub_unit(region.unit)
            .ok_or(ExpansionError::NoMatch)?;
        let ByteBacking::StreamSlice { layer_range, .. } = &detail.backing else {
            return Err(ExpansionError::NoMatch);
        };
        let start = region.start as usize;
        let end = start
            .checked_add(layer_range.len())
            .ok_or(ExpansionError::NoMatch)?;
        if unit.inspect_target != detail.target
            || unit.byte_range != *layer_range
            || detail.raw_bytes.len() != layer_range.len()
            || self.raw_bytes.get(start..end) != Some(&detail.raw_bytes[..])
        {
            return Err(ExpansionError::NoMatch);
        }
        let old = &self.tree.nodes[region.branch.index()];
        let source = &detail.tree;
        let branch = source
            .nodes
            .iter()
            .find(|n| {
                n.parent == Some(NodeId(0))
                    && n.desc == old.desc
                    && n.span.end.byte.checked_add(region.start).is_some()
                    && n.span.start.shifted_bytes(region.start) == old.span.start
                    && n.span.end.shifted_bytes(region.start) <= old.span.end
            })
            .ok_or(ExpansionError::NoMatch)?;
        let roots = source
            .nodes
            .iter()
            .filter(|n| n.parent == Some(branch.id))
            .map(|n| n.id)
            .collect::<Vec<_>>();
        if roots.is_empty() || !matches!(branch.value, SyntaxValue::Group) {
            return Err(ExpansionError::NoMatch);
        }
        let mut next = self.clone();
        let reject = |e| ExpansionError::rejected(e, Some(region.branch));
        let ids = next.tree.clear_children(region.branch).map_err(reject)?;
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
        for d in source.diagnostics.iter().filter(|d| d.node_id == branch.id) {
            let mut diag = d.clone();
            diag.node_id = region.branch;
            diag.span = diag.span.shifted_bytes(region.start);
            next.tree.diagnostics.push(diag);
        }
        next.tree
            .try_graft(
                region.branch,
                Graft::Selected {
                    tree: source,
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
        next.revision = session.revision;
        next.unit_pages.insert(region.unit, detail.error_message);
        Ok(next)
    }
}
