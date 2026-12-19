//! Append children to a finished tree under the same output budgets as [`super::SyntaxTreeBuilder`].
//!
//! Lazy table expansion runs after inspection has finished, so the builder that normally
//! enforces `MAX_NODES`, `MAX_DEPTH` and the byte budgets no longer exists. Every later
//! mutation goes through [`SyntaxTree::try_graft`] so these limits keep a single owner.
use std::{borrow::Cow, ops::Range};

use super::{
    BitCoding, BitSpan, FieldDescriptor, NodeId, NodeStatus, SyntaxAttachment, SyntaxDiagnostic,
    SyntaxNode, SyntaxTree, SyntaxValue,
    builder::{MAX_DEPTH, Usage, display_bytes},
    record_escape_sorted,
};

/// One synthetic child appended by [`Graft::Nodes`].
#[derive(Debug, Clone)]
pub struct PendingNode {
    pub desc: &'static FieldDescriptor,
    pub index: Option<u32>,
    pub span: BitSpan,
    pub coding: BitCoding,
    pub value: SyntaxValue,
    pub meaning: Option<Cow<'static, str>>,
    pub status: NodeStatus,
}

/// Children to append beneath an existing node.
#[derive(Debug, Clone, Copy)]
pub enum Graft<'a> {
    /// Direct synthetic children, such as split [`SyntaxValue::OmittedRange`] groups.
    Nodes(&'a [PendingNode]),
    /// Selected roots of an independently inspected tree, with all of their descendants,
    /// diagnostics and attachments. Spans and byte ranges are shifted by `byte_shift`.
    Selected {
        tree: &'a SyntaxTree,
        roots: &'a [NodeId],
        byte_shift: u32,
    },
}

/// Why a [`Graft`] was rejected. The target tree is left unchanged in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GraftError {
    #[error("graft parent node does not exist")]
    UnknownParent,
    #[error("graft root node does not exist in the source tree")]
    UnknownRoot,
    #[error("graft would exceed the syntax tree depth budget")]
    Depth,
    #[error("graft would exceed the syntax tree output budget")]
    Budget,
}

impl SyntaxTree {
    /// Append `graft` beneath `parent` only if the whole batch fits the remaining budgets.
    ///
    /// Returns the half-open range of newly assigned node ids. On error nothing is written,
    /// so an unexpanded omitted range stays visible as partial coverage.
    pub fn try_graft(
        &mut self,
        parent: NodeId,
        graft: Graft<'_>,
    ) -> Result<Range<NodeId>, GraftError> {
        let parent_depth = self.get(parent).ok_or(GraftError::UnknownParent)?.depth;
        let first = NodeId(self.nodes.len() as u32);
        match graft {
            Graft::Nodes(nodes) => {
                let depth = parent_depth.saturating_add(1);
                let mut extra = Usage {
                    nodes: nodes.len(),
                    ..Default::default()
                };
                for n in nodes {
                    extra.display += display_bytes(&n.value, n.meaning.as_deref());
                }
                self.check_fits(depth, &extra)?;
                for n in nodes {
                    let id = NodeId(self.nodes.len() as u32);
                    self.nodes.push(SyntaxNode {
                        id,
                        parent: Some(parent),
                        depth,
                        desc: n.desc,
                        index: n.index,
                        span: n.span,
                        coding: n.coding,
                        value: n.value.clone(),
                        meaning: n.meaning.clone(),
                        status: n.status,
                    });
                }
            }
            Graft::Selected {
                tree,
                roots,
                byte_shift,
            } => {
                let plan = SelectionPlan::new(tree, roots, parent_depth)?;
                let mut extra = Usage::default();
                let mut max_depth = parent_depth;
                for &(old, depth) in &plan.order {
                    let n = &tree.nodes[old.index()];
                    extra.nodes += 1;
                    extra.display += display_bytes(&n.value, n.meaning.as_deref());
                    max_depth = max_depth.max(depth);
                }
                for d in plan.diagnostics(tree) {
                    extra.diagnostics += size_of::<SyntaxDiagnostic>() + d.message.len();
                }
                for a in plan.attachments(tree) {
                    extra.display += size_of::<SyntaxAttachment>() + a.bytes.len();
                    extra.include_tree(&a.tree);
                }
                self.check_fits(max_depth, &extra)?;
                self.commit_selection(parent, tree, &plan, byte_shift);
            }
        }
        Ok(first..NodeId(self.nodes.len() as u32))
    }

    fn check_fits(&self, max_new_depth: u16, extra: &Usage) -> Result<(), GraftError> {
        if usize::from(max_new_depth) >= MAX_DEPTH {
            return Err(GraftError::Depth);
        }
        let mut current = Usage::default();
        current.include_tree(self);
        if current.fits(extra) {
            Ok(())
        } else {
            Err(GraftError::Budget)
        }
    }

    fn commit_selection(
        &mut self,
        parent: NodeId,
        src: &SyntaxTree,
        plan: &SelectionPlan,
        byte_shift: u32,
    ) {
        let mut id_map: Vec<Option<NodeId>> = vec![None; src.nodes.len()];
        for &(old, depth) in &plan.order {
            let old_node = &src.nodes[old.index()];
            let new_parent = if plan.is_root(old) {
                parent
            } else {
                // Pre-order guarantees the parent was committed first.
                old_node
                    .parent
                    .and_then(|p| id_map[p.index()])
                    .unwrap_or(parent)
            };
            let new_id = NodeId(self.nodes.len() as u32);
            id_map[old.index()] = Some(new_id);
            let mut node = old_node.clone();
            node.id = new_id;
            node.parent = Some(new_parent);
            node.depth = depth;
            node.span = node.span.shifted_bytes(byte_shift);
            if let SyntaxValue::BytesRange { start, len } = node.value {
                node.value = SyntaxValue::BytesRange {
                    start: start.saturating_add(byte_shift),
                    len,
                };
            }
            self.nodes.push(node);
        }
        for d in plan.diagnostics(src) {
            let mut d = d.clone();
            d.node_id = id_map[d.node_id.index()].unwrap_or(parent);
            d.span = d.span.shifted_bytes(byte_shift);
            self.diagnostics.push(d);
        }
        for a in plan.attachments(src) {
            let mut a = a.clone();
            a.parent_node = id_map[a.parent_node.index()].unwrap_or(parent);
            self.attachments.push(a);
        }
        for &esc in &src.ebsp_escapes {
            if plan.covers_byte(src, esc) {
                record_escape_sorted(&mut self.ebsp_escapes, esc.saturating_add(byte_shift));
            }
        }
        self.output_budget_exhausted |= src.output_budget_exhausted;
    }
}

/// Pre-order walk of the selected roots, computed once before any write.
struct SelectionPlan {
    /// `(source id, depth in the target tree)` in pre-order.
    order: Vec<(NodeId, u16)>,
    selected: Vec<bool>,
    roots: Vec<NodeId>,
}

impl SelectionPlan {
    fn new(src: &SyntaxTree, roots: &[NodeId], parent_depth: u16) -> Result<Self, GraftError> {
        let mut children: Vec<Vec<NodeId>> = vec![Vec::new(); src.nodes.len()];
        for n in &src.nodes {
            if let Some(p) = n.parent
                && let Some(list) = children.get_mut(p.index())
            {
                list.push(n.id);
            }
        }
        let mut selected = vec![false; src.nodes.len()];
        let mut order = Vec::new();
        let mut stack: Vec<(NodeId, u16)> = Vec::with_capacity(roots.len());
        for &r in roots.iter().rev() {
            if src.get(r).is_none() {
                return Err(GraftError::UnknownRoot);
            }
            stack.push((r, parent_depth.saturating_add(1)));
        }
        while let Some((id, depth)) = stack.pop() {
            if std::mem::replace(&mut selected[id.index()], true) {
                continue;
            }
            order.push((id, depth));
            for &c in children[id.index()].iter().rev() {
                stack.push((c, depth.saturating_add(1)));
            }
        }
        Ok(Self {
            order,
            selected,
            roots: roots.to_vec(),
        })
    }

    fn is_root(&self, id: NodeId) -> bool {
        self.roots.contains(&id)
    }

    fn diagnostics<'t>(&self, src: &'t SyntaxTree) -> impl Iterator<Item = &'t SyntaxDiagnostic> {
        let selected = &self.selected;
        src.diagnostics
            .iter()
            .filter(move |d| selected.get(d.node_id.index()).copied().unwrap_or(false))
    }

    fn attachments<'t>(&self, src: &'t SyntaxTree) -> impl Iterator<Item = &'t SyntaxAttachment> {
        let selected = &self.selected;
        src.attachments.iter().filter(move |a| {
            selected
                .get(a.parent_node.index())
                .copied()
                .unwrap_or(false)
        })
    }

    fn covers_byte(&self, src: &SyntaxTree, byte: u32) -> bool {
        self.roots.iter().any(|r| {
            src.get(*r)
                .is_some_and(|n| n.span.byte_range().contains(&(byte as usize)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::tree::{
        BitOrder, BitPos, DisplayHint, FieldRole,
        builder::{MAX_DEPTH, MAX_NODES},
    };

    const FIELD: FieldDescriptor = FieldDescriptor {
        name: "entries",
        rust_name: "entries",
        role: FieldRole::Scope,
        display: DisplayHint::Default,
        unit: None,
        doc: None,
    };
    static FIELD_REF: FieldDescriptor = FIELD;

    fn node(id: u32, parent: Option<u32>, depth: u16) -> SyntaxNode {
        SyntaxNode {
            id: NodeId(id),
            parent: parent.map(NodeId),
            depth,
            desc: &FIELD_REF,
            index: Some(id),
            span: BitSpan::empty(BitPos::from_byte(0), BitOrder::Msb0),
            coding: BitCoding::Group,
            value: SyntaxValue::Group,
            meaning: None,
            status: NodeStatus::Ok,
        }
    }

    fn pending(n: usize) -> Vec<PendingNode> {
        (0..n)
            .map(|i| PendingNode {
                desc: &FIELD_REF,
                index: Some(i as u32),
                span: BitSpan::from_byte_range(i, i + 1),
                coding: BitCoding::BytesBe(1),
                value: SyntaxValue::UInt(i as u64),
                meaning: None,
                status: NodeStatus::Ok,
            })
            .collect()
    }

    #[test]
    fn graft_is_rejected_atomically_when_it_would_exceed_max_nodes() {
        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        for i in 1..(MAX_NODES as u32 - 1) {
            tree.nodes.push(node(i, Some(0), 1));
        }
        let before = tree.nodes.len();
        assert_eq!(
            tree.try_graft(NodeId(0), Graft::Nodes(&pending(2))),
            Err(GraftError::Budget)
        );
        assert_eq!(tree.nodes.len(), before);
        assert!(!tree.output_budget_exhausted);
        let added = tree
            .try_graft(NodeId(0), Graft::Nodes(&pending(1)))
            .unwrap();
        assert_eq!(added, NodeId(before as u32)..NodeId(before as u32 + 1));
        assert_eq!(tree.nodes.len(), MAX_NODES);
    }

    #[test]
    fn graft_rejects_depth_and_unknown_nodes() {
        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        tree.nodes.push(node(1, Some(0), MAX_DEPTH as u16 - 1));
        assert_eq!(
            tree.try_graft(NodeId(1), Graft::Nodes(&pending(1))),
            Err(GraftError::Depth)
        );
        assert_eq!(
            tree.try_graft(NodeId(9), Graft::Nodes(&pending(1))),
            Err(GraftError::UnknownParent)
        );
        let src = tree.clone();
        assert_eq!(
            tree.try_graft(
                NodeId(0),
                Graft::Selected {
                    tree: &src,
                    roots: &[NodeId(7)],
                    byte_shift: 0
                }
            ),
            Err(GraftError::UnknownRoot)
        );
    }

    #[test]
    fn selected_graft_shifts_spans_and_keeps_diagnostics_of_selected_nodes() {
        let mut src = SyntaxTree::default();
        src.nodes.push(node(0, None, 0));
        let mut entry = node(1, Some(0), 1);
        entry.span = BitSpan::from_byte_range(4, 6);
        src.nodes.push(entry);
        let mut field = node(2, Some(1), 2);
        field.span = BitSpan::from_byte_range(4, 5);
        field.status = NodeStatus::Invalid;
        src.nodes.push(field);
        src.nodes.push(node(3, Some(0), 1));
        src.diagnostics.push(SyntaxDiagnostic {
            node_id: NodeId(2),
            span: BitSpan::from_byte_range(4, 5),
            message: "bad".into(),
        });
        src.diagnostics.push(SyntaxDiagnostic {
            node_id: NodeId(3),
            span: BitSpan::from_byte_range(0, 0),
            message: "unselected".into(),
        });

        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        let added = tree
            .try_graft(
                NodeId(0),
                Graft::Selected {
                    tree: &src,
                    roots: &[NodeId(1)],
                    byte_shift: 100,
                },
            )
            .unwrap();
        assert_eq!(added, NodeId(1)..NodeId(3));
        assert_eq!(tree.nodes[1].parent, Some(NodeId(0)));
        assert_eq!(tree.nodes[1].depth, 1);
        assert_eq!(tree.nodes[2].parent, Some(NodeId(1)));
        assert_eq!(tree.nodes[2].depth, 2);
        assert_eq!(tree.nodes[2].span.byte_range(), 104..105);
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, NodeId(2));
        assert_eq!(tree.diagnostics[0].span.byte_range(), 104..105);
    }
}
