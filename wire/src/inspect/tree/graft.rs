//! Append children to a finished tree under the same output budgets as [`super::SyntaxTreeBuilder`].
//!
//! Lazy table expansion runs after inspection has finished, so the builder that normally
//! enforces `MAX_NODES`, `MAX_DEPTH` and the byte budgets no longer exists. Every later
//! mutation goes through [`SyntaxTree::try_graft`] so these limits keep a single owner.
use std::{borrow::Cow, ops::Range};

use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{
    BitCoding, BitPos, BitSpan, FieldDescriptor, NodeId, NodeStatus, SyntaxAttachment,
    SyntaxDiagnostic, SyntaxNode, SyntaxTree, SyntaxValue,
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
    /// The source is an inspection of a whole embedded unit. Its enclosing
    /// nodes already exist in the destination. Unlike a selection from a
    /// larger record, this retains failures with no surviving child node.
    Unwrapped {
        tree: &'a SyntaxTree,
        /// Source node represented by the existing destination parent.
        wrapper: NodeId,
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

impl Diagnostic for GraftError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::UnknownParent => reason!("wire.graft.unknown_parent"),
            Self::UnknownRoot => reason!("wire.graft.unknown_root"),
            Self::Depth => reason!("wire.graft.depth_budget"),
            Self::Budget => reason!("wire.graft.output_budget"),
        })
    }
}

impl SyntaxTree {
    /// Clear a branch on a private candidate before replacing its children
    /// with [Self::try_graft]. A lazy branch may have been appended after
    /// unrelated siblings. Keep all their links and return the id translation
    /// for owners of external node references. The branch id itself is stable.
    pub fn clear_children(&mut self, parent: NodeId) -> Result<Vec<Option<NodeId>>, GraftError> {
        let span = self.get(parent).ok_or(GraftError::UnknownParent)?.span;
        let mut ids: Vec<Option<NodeId>> = Vec::with_capacity(self.nodes.len());
        let mut next = 0;
        self.nodes.retain_mut(|node| {
            // The arena allocates every parent before any of its children.
            if let Some(old) = node.parent {
                if old == parent || ids[old.index()].is_none() {
                    ids.push(None);
                    return false;
                }
                node.parent = ids[old.index()];
            }
            node.id = NodeId(next);
            ids.push(Some(node.id));
            next += 1;
            true
        });
        self.length_bounds.retain_mut(|bound| {
            if let Some(remapped) = bound.remap(&ids) {
                *bound = remapped;
                true
            } else {
                false
            }
        });
        self.diagnostics.retain_mut(|d| {
            if (d.node_id != parent || d.is_budget_notice())
                && let Some(id) = ids[d.node_id.index()]
            {
                d.node_id = id;
                true
            } else {
                false
            }
        });
        self.attachments.retain_mut(|a| {
            if a.parent_node != parent
                && let Some(id) = ids[a.parent_node.index()]
            {
                a.parent_node = id;
                true
            } else {
                false
            }
        });
        self.ebsp_escapes
            .retain(|byte| !span.contains_bit(BitPos::new(*byte, 0)));
        Ok(ids)
    }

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
                if nodes.is_empty() {
                    return Ok(first..first);
                }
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
            }
            | Graft::Unwrapped {
                tree,
                roots,
                byte_shift,
                ..
            } => {
                let wrapper = match graft {
                    Graft::Unwrapped { wrapper, .. } => Some(wrapper),
                    _ if roots.is_empty() => return Ok(first..first),
                    _ => None,
                };
                let plan = SelectionPlan::new(tree, roots, parent_depth, wrapper)?;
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
                    extra.include_attachment(&a.tree, a.bytes.len());
                }
                self.check_fits(max_depth, &extra)?;
                self.commit_selection(parent, tree, &plan, byte_shift);
                // Only the caller knows that the unselected wrapper owns
                // exactly this unit. A table page or suffix has no such proof.
                if wrapper.is_some() || plan.selected.first() == Some(&true) {
                    self.omitted_child_failure |= tree.omitted_child_failure;
                }
            }
        }
        Ok(first..NodeId(self.nodes.len() as u32))
    }

    fn check_fits(&self, max_new_depth: u16, extra: &Usage) -> Result<(), GraftError> {
        if usize::from(max_new_depth) >= MAX_DEPTH {
            return Err(GraftError::Depth);
        }
        let mut current = Usage::default();
        current.include_mounted(self);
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
        self.length_bounds
            .extend(src.length_bounds.iter().filter_map(|b| b.remap(&id_map)));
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
        if src.output_budget_exhausted {
            self.note_budget_exhaustion();
        }
    }
}

/// Pre-order walk of the selected roots, computed once before any write.
struct SelectionPlan {
    wrapper: Option<NodeId>,
    /// `(source id, depth in the target tree)` in pre-order.
    order: Vec<(NodeId, u16)>,
    selected: Vec<bool>,
    roots: Vec<NodeId>,
}

impl SelectionPlan {
    fn new(
        src: &SyntaxTree,
        roots: &[NodeId],
        parent_depth: u16,
        wrapper: Option<NodeId>,
    ) -> Result<Self, GraftError> {
        if wrapper.is_some_and(|id| src.get(id).is_none()) {
            return Err(GraftError::UnknownRoot);
        }
        let mut requested = vec![false; src.nodes.len()];
        for &r in roots {
            if src.get(r).is_none() {
                return Err(GraftError::UnknownRoot);
            }
            requested[r.index()] = true;
        }
        // Keep only top-level, deduplicated roots so a nested ancestor+descendant pair stays
        // attached under its ancestor with consistent depth instead of being reparented.
        let mut added = vec![false; src.nodes.len()];
        let mut effective_roots = Vec::with_capacity(roots.len());
        for &r in roots {
            if added[r.index()] {
                continue;
            }
            let mut covered_by_ancestor = false;
            let mut cur = src.nodes[r.index()].parent;
            let mut steps = 0usize;
            while let Some(pid) = cur {
                if steps >= src.nodes.len() {
                    break;
                }
                steps += 1;
                if requested.get(pid.index()).copied().unwrap_or(false) {
                    covered_by_ancestor = true;
                    break;
                }
                cur = src.get(pid).and_then(|n| n.parent);
            }
            if !covered_by_ancestor {
                added[r.index()] = true;
                effective_roots.push(r);
            }
        }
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
        let mut stack: Vec<(NodeId, u16)> = Vec::with_capacity(effective_roots.len());
        for &r in effective_roots.iter().rev() {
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
            wrapper,
            order,
            selected,
            roots: effective_roots,
        })
    }

    fn is_root(&self, id: NodeId) -> bool {
        self.roots.contains(&id)
    }

    fn diagnostics<'t>(&self, src: &'t SyntaxTree) -> impl Iterator<Item = &'t SyntaxDiagnostic> {
        let selected = &self.selected;
        src.diagnostics.iter().filter(move |d| {
            selected.get(d.node_id.index()).is_some_and(|&chosen| {
                (chosen || self.wrapper == Some(d.node_id)) && !d.is_budget_notice()
            })
        })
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
        key: "test/entries@1",
        semantics: &crate::Semantics::NONE,
        owner: None,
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
    fn clearing_a_branch_preserves_later_siblings_and_their_mounted_evidence() {
        let mut tree = SyntaxTree {
            nodes: vec![
                node(0, None, 0),
                node(1, Some(0), 1),
                node(2, Some(1), 2),
                node(3, Some(0), 1),
                node(4, Some(2), 3),
                node(5, Some(3), 2),
            ],
            ebsp_escapes: vec![2, 5],
            ..Default::default()
        };
        tree.nodes[1].span = BitSpan::from_byte_range(0, 4);
        for id in [4, 5] {
            tree.diagnostics.push(SyntaxDiagnostic::error(
                NodeId(id),
                BitSpan::from_byte_range(id as usize, id as usize + 1),
                "diagnostic".into(),
            ));
            tree.attach_decoded(
                NodeId(id),
                "bytes",
                bytes::Bytes::new(),
                SyntaxTree::default(),
            );
        }
        assert_eq!(
            tree.clear_children(NodeId(7)),
            Err(GraftError::UnknownParent)
        );
        let ids = tree.clear_children(NodeId(1)).unwrap();
        assert_eq!(
            ids,
            [
                Some(NodeId(0)),
                Some(NodeId(1)),
                None,
                Some(NodeId(2)),
                None,
                Some(NodeId(3))
            ]
        );
        assert_eq!(tree.nodes[3].parent, Some(NodeId(2)));
        assert_eq!(tree.nodes[3].index, Some(5));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, NodeId(3));
        assert_eq!(tree.attachments.len(), 1);
        assert_eq!(tree.attachments[0].parent_node, NodeId(3));
        assert_eq!(tree.ebsp_escapes, [5]);
        tree.try_graft(NodeId(1), Graft::Nodes(&pending(2)))
            .unwrap();
        assert_eq!(tree.nodes[4].parent, Some(NodeId(1)));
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
        src.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(2),
            BitSpan::from_byte_range(4, 5),
            "bad".into(),
        ));
        src.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(3),
            BitSpan::from_byte_range(0, 0),
            "unselected".into(),
        ));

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

    #[test]
    fn selected_graft_handles_nested_and_duplicate_roots_preserving_depth_invariant() {
        let mut src = SyntaxTree::default();
        src.nodes.push(node(0, None, 0));
        src.nodes.push(node(1, Some(0), 1));
        src.nodes.push(node(2, Some(1), 2));
        src.nodes.push(node(3, Some(2), 3));

        for roots in [
            vec![NodeId(1), NodeId(2)],
            vec![NodeId(2), NodeId(1)],
            vec![NodeId(1), NodeId(1), NodeId(3)],
        ] {
            let mut tree = SyntaxTree::default();
            tree.nodes.push(node(0, None, 0));
            let added = tree
                .try_graft(
                    NodeId(0),
                    Graft::Selected {
                        tree: &src,
                        roots: &roots,
                        byte_shift: 0,
                    },
                )
                .unwrap();
            assert_eq!(added, NodeId(1)..NodeId(4));
            for n in &tree.nodes[1..] {
                let p = tree.get(n.parent.unwrap()).unwrap();
                assert_eq!(n.depth, p.depth + 1, "broken depth invariant at {:?}", n.id);
            }
            assert_eq!(tree.nodes[1].parent, Some(NodeId(0)));
            assert_eq!(tree.nodes[2].parent, Some(NodeId(1)));
            assert_eq!(tree.nodes[3].parent, Some(NodeId(2)));
        }
    }

    #[test]
    fn a_mounted_root_never_owns_or_charges_the_output_notice() {
        use super::super::builder::MAX_DIAGNOSTIC_BYTES;
        let mut src = SyntaxTree {
            nodes: vec![node(0, None, 0)],
            output_budget_exhausted: true,
            ..Default::default()
        };
        src.diagnostics
            .push(SyntaxDiagnostic::budget_notice(src.nodes[0].span.end));
        let mut tree = SyntaxTree {
            nodes: vec![node(0, None, 0), node(1, Some(0), 1)],
            ..Default::default()
        };
        tree.nodes[0].span = BitSpan::from_byte_range(0, 9);
        // Exactly enough space for one genuine error. Notices are a
        // single out-of-band fact about the destination coordinate space.
        tree.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(0),
            tree.nodes[0].span,
            "x".repeat(MAX_DIAGNOSTIC_BYTES - size_of::<SyntaxDiagnostic>()),
        ));
        for shift in [1, 2] {
            tree.try_graft(
                NodeId(1),
                Graft::Selected {
                    tree: &src,
                    roots: &[NodeId(0)],
                    byte_shift: shift,
                },
            )
            .unwrap();
            tree.mount_subtree(NodeId(1), shift + 2, src.clone())
                .unwrap();
        }
        for clear in [false, true] {
            if clear {
                tree.clear_children(NodeId(1)).unwrap();
            }
            assert!(tree.output_budget_exhausted);
            assert_eq!(tree.diagnostics.len(), 2);
            let d = &tree.diagnostics[1];
            assert!(d.is_budget_notice());
            assert_eq!(d.node_id, NodeId(0));
            assert_eq!(d.span.start, tree.nodes[0].span.end);
            assert_eq!(d.span.end, d.span.start);
        }
        tree.clear_children(NodeId(0)).unwrap();
        assert_eq!(tree.diagnostics.len(), 1);
        assert!(tree.diagnostics[0].is_budget_notice());
    }

    #[test]
    fn selected_graft_propagates_budget_diagnostic_when_root_is_excluded() {
        let mut src = SyntaxTree::default();
        src.nodes.push(node(0, None, 0));
        src.nodes.push(node(1, Some(0), 1));
        src.output_budget_exhausted = true;
        src.diagnostics
            .push(SyntaxDiagnostic::budget_notice(BitPos::from_byte(0)));
        src.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(1),
            src.nodes[1].span,
            super::super::BUDGET_EXHAUSTED_MESSAGE.into(),
        ));

        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        tree.try_graft(
            NodeId(0),
            Graft::Selected {
                tree: &src,
                roots: &[NodeId(1)],
                byte_shift: 0,
            },
        )
        .unwrap();
        assert!(tree.output_budget_exhausted);
        assert!(tree.has_budget_diagnostic());
        assert!(tree.has_non_budget_diagnostics());
        for diagnostic in &mut tree.diagnostics {
            diagnostic.message.clear();
        }
        assert!(tree.has_budget_diagnostic());
        assert!(tree.has_non_budget_diagnostics());
        assert_eq!(
            tree.diagnostics
                .iter()
                .filter(|d| d.is_budget_notice())
                .count(),
            1
        );
    }

    #[test]
    fn only_a_whole_record_graft_inherits_an_unlocated_failure() {
        let mut src = SyntaxTree::default();
        src.nodes.push(node(0, None, 0));
        src.nodes.push(node(1, Some(0), 1));
        src.output_budget_exhausted = true;
        src.omitted_child_failure = true;
        for id in [NodeId(0), NodeId(1)] {
            let mut tree = SyntaxTree::default();
            tree.nodes.push(node(0, None, 0));
            tree.try_graft(
                NodeId(0),
                Graft::Selected {
                    tree: &src,
                    roots: &[id],
                    byte_shift: 0,
                },
            )
            .unwrap();
            assert!(tree.output_budget_exhausted);
            assert_eq!(tree.coverage().failed_child.is_some(), id == NodeId(0));
        }
        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        let unwrapped = Graft::Unwrapped {
            tree: &src,
            wrapper: NodeId(0),
            roots: &[NodeId(1)],
            byte_shift: 2,
        };
        assert_eq!(
            tree.try_graft(NodeId(9), unwrapped),
            Err(GraftError::UnknownParent)
        );
        assert!(!tree.omitted_child_failure);
        tree.try_graft(NodeId(0), unwrapped).unwrap();
        assert_eq!(
            tree.coverage().failed_child,
            Some(super::super::ChildFailure::Omitted)
        );
        assert!(tree.has_budget_diagnostic());
        assert!(!tree.has_non_budget_diagnostics());
        tree.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(0),
            tree.nodes[0].span,
            "partition did not match".into(),
        ));
        assert!(tree.has_non_budget_diagnostics());
    }

    #[test]
    fn unwrapped_without_emitted_roots_keeps_coverage_and_shifted_diagnostics() {
        let mut src = SyntaxTree::default();
        src.nodes.push(node(0, None, 0));
        src.output_budget_exhausted = true;
        src.omitted_child_failure = true;
        let mut parent = SyntaxTree::default();
        parent.nodes.push(node(0, None, 0));
        parent.nodes.push(node(1, Some(0), 1));
        let graft = |tree: &mut SyntaxTree, src: &SyntaxTree| {
            tree.try_graft(
                NodeId(1),
                Graft::Unwrapped {
                    tree: src,
                    wrapper: NodeId(0),
                    roots: &[],
                    byte_shift: 3,
                },
            )
            .unwrap()
        };
        let mut omitted = parent.clone();
        assert!(graft(&mut omitted, &src).is_empty());
        assert!(omitted.has_budget_diagnostic());
        assert_eq!(
            omitted.coverage().failed_child,
            Some(super::super::ChildFailure::Omitted)
        );
        src.diagnostics.push(SyntaxDiagnostic::error(
            NodeId(0),
            BitSpan::from_byte_range(1, 2),
            "outer control".into(),
        ));
        assert!(graft(&mut parent, &src).is_empty());
        assert_eq!(parent.diagnostics[0].node_id, NodeId(1));
        assert_eq!(parent.diagnostics[0].span.byte_range(), 4..5);
        assert_eq!(
            parent.coverage().failed_child,
            Some(super::super::ChildFailure::Diagnostic(BitPos::from_byte(4)))
        );
        assert!(parent.is_partial());
    }

    #[test]
    fn empty_graft_at_max_depth_succeeds_without_mutating_tree() {
        let mut tree = SyntaxTree::default();
        tree.nodes.push(node(0, None, 0));
        tree.nodes.push(node(1, Some(0), MAX_DEPTH as u16 - 1));
        let src = SyntaxTree::default();
        assert_eq!(
            tree.try_graft(NodeId(1), Graft::Nodes(&[])),
            Ok(NodeId(2)..NodeId(2))
        );
        assert_eq!(
            tree.try_graft(
                NodeId(1),
                Graft::Selected {
                    tree: &src,
                    roots: &[],
                    byte_shift: 0,
                }
            ),
            Ok(NodeId(2)..NodeId(2))
        );
        assert_eq!(tree.nodes.len(), 2);
    }
}
